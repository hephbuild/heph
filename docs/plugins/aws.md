# The `aws` plugin

The `aws` plugin carries everything heph knows about AWS credentials: the
`aws` presenter (an AWS credential process, or a web identity, merged into one
generated config per target), the `aws` material kind (`access_key_id`,
`secret_access_key`, optional `session_token`), and the BUILD functions
`heph.aws.sso_profile`, `heph.aws.ecr_login`, `heph.aws.process` and
`heph.aws.web_identity`. The credential model those build on, the chain, the
generic sources and the presentation shapes, is in
[docs/CREDENTIALS.md](../CREDENTIALS.md).

## Setup

The plugin ships as its own cdylib, `heph-aws-plugin`. A workspace that calls
`heph.aws.*`, or presents through a `helper` naming `"aws"`, adds its manifest
to `plugins:` in `.hephconfig`:

```yaml
plugins:
  - url: https://…/heph-aws-plugin.json   # or `path:` to a local manifest
```

Without it, a BUILD file calling `heph.aws.*` is refused at evaluation, and a
consumer of a credential presenting through `aws` is refused before anything
is acquired (see [What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins)).

The `aws` CLI is never taken from the host: each function that runs it takes
`tools`, the tool targets you declare (`//tools:aws` below; one address or a
list), and `bin`, the CLI's file name in them.

<!-- TODO(D2): a worked `//tools:aws` tool target (AWS CLI v2 for linux/amd64,
linux/arm64 and darwin/arm64), and the laptop + CI chain in full. -->

## Credentials

### `heph.aws.sso_profile`

**`heph.aws.sso_profile(profile, tools, bin = "aws", ttl = None, login = None,
env = None)`**: an AWS SSO (IAM Identity Center) profile. With
`profile = "main"`, `tools = "//tools:aws"`:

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

`tools` is the exec's `tools` as given: one address or a list, in order.
The `aws` the command runs must be a file one of them provides, and so must
each login argv[0], so a login script goes there too: the script as a tool
target, or its interpreter.

Two optional arguments go straight to that exec, for a sign-in that does
more than `aws sso login --profile <profile>`. Each is written only when it
is set, so a call without them expands, and keys, as above.

- **`login`** replaces the default login. It takes what `heph.auth.exec`'s
  `login` takes: one argv, or a list of argvs that `heph auth login` runs in
  order. `login = []` declares none.
- **`env`** sets variables for the command and its `login`, as
  `heph.auth.exec`'s `env` does. `${workspace}` in a value is the workspace
  root. `PATH` is refused.

A workspace that commits its AWS config, with a script that writes the
`sso-session` and the profile into it and picks the role on first login:

```python
heph.aws.sso_profile(
    profile = "dev",
    # The CLI, and the `sso-setup` script its login runs.
    tools   = ["//tools:aws", "//tools:sso_setup"],
    login   = [["sso-setup", "dev"]],
    env     = {"AWS_CONFIG_FILE": "${workspace}/tools/aws/config"},
)
```

### `heph.aws.ecr_login`

**`heph.aws.ecr_login(tools, registry = None, bin = "aws", ttl = "11h")`**:
Amazon ECR's registry password. The token lives 12 hours and the CLI reports
no expiry, so the ttl re-acquires an hour early. `registry`
(`<account>.dkr.ecr.<region>.amazonaws.com`) supplies `--region`; any other
host is refused. It presents nothing of its own: present it on the credential
with `heph.oci.docker([...])` (see [the `oci` plugin](oci.md)), and give the AWS
identity it runs as with `credentials = [<aws credential>]`. With `registry =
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

### `heph.aws.process` and `heph.aws.web_identity`

Both are presentations, not sources: put them in `present`.

- **`heph.aws.process(profile = None, default = False)`** presents the
  credential as an AWS credential process: a generated config naming `heph
  __auth-helper aws …` as the profile's `credential_process`, and
  `AWS_CONFIG_FILE` pointing at it. The SDK calls the helper whenever it needs
  fresh material, so it survives expiry mid-run.
- **`heph.aws.web_identity(role, session_name = "heph", profile = None,
  default = False)`** presents an OIDC token as an AWS web identity: a `0600`
  token file, and either the `AWS_WEB_IDENTITY_TOKEN_FILE` / `AWS_ROLE_ARN` /
  `AWS_ROLE_SESSION_NAME` variables or, with `profile`, a web-identity section
  in the same generated config. heph performs no token exchange: the SDK does,
  and re-reads the token file on every refresh.

`heph inspect functions` prints each function's full documentation.

### The `aws` presenter and the `aws` kind

| Presenter | How it is presented | Wire shape |
|---|---|---|
| `aws` | one config file per target, one section per AWS credential (`[default]`, or `[profile <name>]` with `profile`) naming the helper as its `credential_process`, plus `AWS_CONFIG_FILE`. With `role`, the section is a web identity instead and nothing calls back | JSON on stdout: `Version` (must be 1), `AccessKeyId`, `SecretAccessKey`, `SessionToken`, RFC 3339 `Expiration` |

The presenter reads `access_key_id` and `secret_access_key`, each also accepted
under the AWS CLI's spelling. The `aws` kind is the plugin's: a source may
declare `kind = "aws"` (as `sso_profile`'s expansion does) once the workspace
configures the plugin (see
[Material kinds](../CREDENTIALS.md#material-kinds-what-a-source-yields-meets-what-a-presenter-reads)).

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
        # Presented as heph.aws.process(profile = "ecr"), the default.
        heph.aws.sso_profile(profile = "ecr", tools = "//tools:aws",
                             env   = {"AWS_CONFIG_FILE": "${workspace}/tools/aws/config"},
                             login = [["aws", "sso", "login", "--sso-session", "corp"]]),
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
  `AWS_ACCESS_KEY_ID` and the like, which `heph.aws.web_identity` without `profile`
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

These rules are the `aws` plugin's claims (see "A presenter checks its own
config" under [Sources and presenters are plugin components](../CREDENTIALS.md#sources-and-presenters-are-plugin-components));
nothing in the host or in `auth` knows them.

### EKS

EKS needs no function: its kubeconfig already names `aws eks get-token` as its
exec plugin, and that signs with the presented profile. See
[GKE and EKS use no function](k8s.md#gke-and-eks-use-no-function) on the `k8s`
page.

## Recipes

<!-- TODO(D2): `aws sso login` on a laptop + web identity on GitHub Actions,
one credential; ECR push with `ecr_login` + `heph.oci.docker`; EKS kubectl
through `aws eks update-kubeconfig`; Terraform with two accounts. Name the
test beside each snippet. -->

## Remote cache

<!-- TODO(cred/5): the `s3://` backend (R2 and MinIO through an endpoint),
its environment and credentials. -->

## Troubleshooting

<!-- TODO(D2): `heph auth explain`, `heph tool plugins`, and the common
errors verbatim (missing plugin entry, profile clash, expired SSO session). -->
