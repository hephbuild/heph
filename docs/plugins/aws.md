# The `aws` plugin

The `aws` plugin holds everything heph knows about AWS credentials:

- The `aws` presenter presents an AWS credential process or a web identity. It
  writes one generated config per target.
- The `aws.s3` presenter signs S3 downloads.
- The `aws` material kind has the fields `access_key_id`, `secret_access_key`
  and, optionally, `session_token`.
- The `aws.sso_account` source is an IAM Identity Center account. heph signs in
  to it itself.
- The BUILD functions are `heph.aws.sso_account`, `heph.aws.sso_profile`,
  `heph.aws.ecr_login`, `heph.aws.process`, `heph.aws.web_identity`,
  `heph.aws.s3_auth` and [`heph.aws.s3_object`](#downloading-s3-objects).

[docs/CREDENTIALS.md](../CREDENTIALS.md) describes the credential model: the
chain, the generic sources and the presentation shapes.

## Setup

The plugin ships as its own cdylib, `plugin-aws`. A workspace needs it if it
calls `heph.aws.*`, or presents through a `helper` that names `"aws"`. Add its
manifest to `plugins:` in `.hephconfig`:

```yaml
plugins:
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/plugin-aws.json
    checksum: sha256:…   # pins the manifest; the manifest pins the cdylib
```

The plugin is not built into heph. `<version>` is a heph release. The
`checksum` is the content of the `plugin-aws.json.sha256` asset, which that
release publishes beside the manifest. For a local build, use `path:` to its
manifest instead of `url:`.

Once the plugin loads, `heph tool plugin list` lists it with its functions
(`heph.aws.sso_profile`, …). `heph inspect functions` prints the documentation
of each function.

Without the plugin, heph refuses:

- a BUILD file that calls `heph.aws.*`, at evaluation;
- a consumer of a credential that presents through `aws`, before it acquires
  anything (see [What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins)).

heph never takes the `aws` CLI from the host. Each function that runs the CLI
takes two arguments:

- `tools`: the tool targets you declare, as one address or a list
  (`//tools:aws` below).
- `bin`: the file name of the CLI in them.

### The `aws` tool target

The builtin `nix` driver gives the same pinned CLI on all three platforms. It
needs `nix` on the host:

```python
# //tools/BUILD
NIXPKGS = "github:NixOS/nixpkgs/<pinned commit>"

# One output, `aws`: what `tools` names.
target(name = "aws", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.awscli2"], programs = ["aws"])
```

Other ways:

- **The CLI already on heph's `PATH`** (a devenv shell, Homebrew):
  use `tools = "//@heph/bin:aws"`, heph's target for a host binary. Nothing is
  pinned: each machine runs the version it has.
- **A download.** AWS ships CLI v2 as an installer, not as one binary: a zip
  that holds `aws/install` on Linux, a `.pkg` on macOS. So a download needs an
  install step per OS. `nix` avoids that.

## What the target sees

| Presentation | Environment | Files (`0600`, gone with the sandbox) |
|---|---|---|
| `heph.aws.process(...)` (the `sso_profile` default) | `AWS_CONFIG_FILE`, `AWS_SHARED_CREDENTIALS_FILE`, `AWS_PROFILE` | `aws-config`, one section per AWS credential, each `credential_process = heph __auth-helper aws …`; `aws-credentials`, empty |
| `heph.aws.web_identity(..., profile = …)` | the same three | `aws-config` with `role_arn`, `web_identity_token_file`, `role_session_name`; the token file |
| `heph.aws.web_identity(...)` without `profile` | `AWS_WEB_IDENTITY_TOKEN_FILE`, `AWS_ROLE_ARN`, `AWS_ROLE_SESSION_NAME` | the token file |

When a target has one AWS credential, that credential is also `[default]`,
whatever its `profile`, and `AWS_PROFILE` is `default`. So a tool that names no
profile reaches it: `aws ecr get-login-password`, a kubeconfig's `aws eks
get-token`, or an SDK with no `profile` setting.

With several AWS credentials, `AWS_PROFILE` is `default` only when one of them
is `[default]` (`default = True` beside `profile`). Otherwise it is
`heph:no-default`.

The region is not a credential. Set `AWS_REGION` in the consumer's `env`, where
it is hashed. The `region` of [`s3_auth`](#hephawss3_auth) is different: it only
scopes a signature.

## Credentials

### `heph.aws.sso_account`

**`heph.aws.sso_account(account_id, start_url, sso_region, tools, role = None,
session = "heph", bin = "aws", ttl = None)`**, plus the shared `when`,
`credentials`, `present` and `hint`: an IAM Identity Center (AWS SSO) account,
with nothing in `~/.aws/config`. Nobody runs `aws configure sso`: heph writes
the AWS config itself, signs in, and asks for the role once.

Use it when an organisation shares accounts, but each person has their own roles
in them. The BUILD file cannot name the role then.

```python
# //auth/BUILD
target(
    name    = "aws",
    driver  = "auth.credential",
    sources = [
        heph.aws.sso_account(
            account_id = "111111111111",
            start_url  = "https://acme.awsapps.com/start",   # the access portal URL
            sso_region = "eu-west-1",                        # the directory's region
            tools      = "//tools:aws",
        ),
    ],
)

# //svc/BUILD
target(
    name        = "whoami",
    driver      = "bash",
    credentials = ["//auth:aws"],
    tools       = ["//tools:aws"],
    env         = {"AWS_REGION": "eu-west-1"},   # the region is the consumer's
    run         = "aws sts get-caller-identity --query Arn --output text > $OUT",
    out         = "arn.txt",
    cache       = False,   # the output names the identity
)
```

Each person signs in once:

```console
$ heph auth login //auth:aws
Attempting to automatically open the SSO authorization page in your default browser.
If the browser does not open or you wish to use a different device to authorize this request, open the following URL:

https://device.sso.eu-west-1.amazonaws.com/

Then enter the code:

ABCD-EFGH
//auth:aws: account 111111111111 at https://acme.awsapps.com/start offers 3 options for role:
  1) Admin
  2) Developer
  3) ReadOnly
role (1-3 or a name): 2
to make it permanent: set `role = "<role>"` on heph.aws.sso_account(...), or HEPH_AWS_ROLE_111111111111=Developer
```

What `heph auth login` does:

1. It signs in to the session with
   `aws sso login --sso-session <session> --use-device-code`. The CLI prints a
   URL and a code, and opens a browser when it can.
   - heph skips this step while the cached SSO token has more than ten minutes
     left and works. `--force` signs in anyway.
   - A token can look fresh but fail, for example after it was revoked at the
     portal. heph then signs in again.
   - Ctrl-C here cancels the login (exit 130).
2. It picks the role. The first of these wins:
   - `role` on the declaration. heph then lists and asks nothing.
   - `HEPH_AWS_ROLE_<account_id>`. Only `heph auth login` reads it. A CI job or
     an agent with no terminal sets it once.
   - The role that an earlier login stored, unless the account no longer offers
     it.
   - The only role you have in the account (`aws sso list-account-roles`).
   - A prompt, on a terminal.

   With no terminal and several roles, the login fails with exit 1. The error
   names the roles and the variable, and `--json` carries them as fields. With
   zero roles, heph refuses the login: you have no access to that account. heph
   stores the answer per person, so it asks once.
3. It writes the account's AWS config.

A build never signs in or prompts. Each acquire runs
`aws configure export-credentials --profile heph --format process` against that
config. It yields material of kind `aws`, which expires when the role
credentials do (one hour by default).

The CLI refreshes the SSO token itself until the session ends. The organisation
sets the length of the session, eight hours by default. After that a build fails
with the `heph auth login` hint.

`heph auth login --rechoose //auth:aws` asks for the role again without a new
sign-in. `heph auth status` shows the account, the role and where the role came
from, and when the session's token expires.

Arguments:

- `account_id`: the 12-digit account.
- `start_url`: the access portal URL, `https://` only. The console's
  `…/start/#/` and `…/start` are the same sign-in.
- `sso_region`: the region of the Identity Center directory.
- `tools`, `bin`: as for every function here. They need **aws CLI 2.22.0 or
  later**, the first version with `--use-device-code`. With an older CLI the
  login fails, and the message says so.
- `session` (default `heph`): the `[sso-session]` name. Accounts with the
  same `start_url`, `sso_region` and `session` share one sign-in: one device
  code covers all of them.
- `role`: skips the choice.
- `ttl`: an expiry for material for which the CLI reports none.
- `present`: defaults to `heph.aws.process()`, the target's `[default]`.

heph checks every argument where it is written. A 13-digit account, an `http://`
URL or a role with a newline fails evaluation, and the error names the argument.

#### What heph writes, and where

Everything is under `~/.heph/auth-state/<digest>/`, with mode `0700`. There is
one directory per session (`start_url`, `sso_region`, `session`). Every checkout
and workspace of the same user shares it. heph writes nothing to the workspace
or to `~/.aws`.

- `config/<hash>`: the generated AWS config. There is one file per account and
  role, and heph writes it once:

  ```ini
  [sso-session heph]
  sso_start_url = https://acme.awsapps.com/start
  sso_region = eu-west-1
  sso_registration_scopes = sso:account:access

  [profile heph]
  sso_session = heph
  sso_account_id = 111111111111
  sso_role_name = Developer
  ```
- `home/`: the `HOME` of the CLI. The CLI writes its SSO token
  (`home/.aws/sso/cache/`) and its cache of role credentials
  (`home/.aws/cli/cache/`) here.
  - The CLI keys the role cache by account and role, not by person. So heph
    clears it at a real sign-in.
  - A build that acquires during the login can write the role credentials of the
    old identity back after that clear. The CLI then serves them until they
    expire. This is the exemption for a vendor tool's own cache across a login
    (see [Credentials](../CREDENTIALS.md#sources-that-sign-in-themselves)).
- `choices.json`: the stored role per account.
- `meta.json`, `generation`: heph's own records.

The CLI runs with `HOME` and `AWS_CONFIG_FILE` set to paths in this directory.
It also gets the usual acquire allowlist (`PATH`, `TMPDIR`, `LANG`, `LC_ALL`,
`TERM`). Only the login also gets the display variables (`DISPLAY`, `BROWSER`,
…), so that the CLI can open a browser. An `AWS_PROFILE` or `AWS_REGION` in
heph's environment never reaches the CLI.

To sign out:

- `heph auth logout --all` deletes these directories: every session of this
  user, for every checkout.
- `heph auth logout <addr>` deletes the directory that its credential signs in
  through. That signs out every account behind that SSO session.

heph never runs `aws sso logout`. On a shared or reused machine (a self-hosted
runner), run `heph auth logout --all` at the end of the job.

#### Proxies and CA bundles

`HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY` (either case) and `AWS_CA_BUNDLE`
pass through from heph's environment to both the login and every acquire.
They choose the transport, never the identity, and are part of no key. Set them
in the environment heph runs in. heph does not read the `ca_bundle` and proxy
settings of `~/.aws/config`.

#### What it costs

- The first `heph auth login` asks for a device code even when you already
  have a valid session in `~/.aws`. The CLI's cache is under heph's state,
  not your home.
- Nothing in `~/.aws/config` applies: not `region`, not `ca_bundle`, not
  `cli_*` settings. Set `AWS_REGION` in the consumer's `env`, and the proxy
  and CA variables above in heph's environment.
- Declarations that share a session but name different `bin`s share one state.
  Two workspaces with two CLI versions are an example. They also share one CLI
  cache, in whatever shape each CLI writes it. A mismatch gives an error (the
  CLI fails, or asks to sign in again). It never serves the wrong identity.
- The sign-in stays on disk, under `~/.heph/auth-state`, until
  `heph auth logout`. It holds the tokens of the SSO session (the refresh token
  included), the stored roles and the generated config. It survives reboots, and
  every checkout shares it. The state grows by a few KB per account and role.
- Accounts behind one SSO session share its sign-in. heph keys the role
  credentials of each account on that account's own login and on the session's
  login.
  - When you choose a role for one account, for the first time or again
    (`--rechoose`), heph fetches only that account's credentials again.
  - heph fetches every account's credentials again after a login that signs in
    again or does not finish. Such a login may have signed in someone else. A
    login signs in again when the device-code flow ran, with `--force`, or when
    the session was signed out.
- A running heph (a long build, watch mode, the editor) keeps the
  credentials it already holds after a logout or a new login, until they
  expire.
- Sign in while no build is running. When `heph auth login` signs in as someone
  else, a build that acquires at the same time can leave the old identity's role
  credentials in the CLI's role cache. The CLI serves them until they expire.
  This is the same exemption for a vendor tool's own cache across a login.

#### Troubleshooting `sso_account`

- `credential //auth:aws needs a sign-in (aws.sso_account(from //tools:aws)): not signed in`:
  you never signed in on this machine, or you logged out. Run
  `heph auth login //auth:aws`.
- `…: the SSO access token expired at <time> and cannot be renewed`: the CLI
  cannot get a new access token. The token file holds no refresh token, or its
  client registration (`registrationExpiresAt`) ended.
  `heph auth login //auth:aws` signs in again.
- `…: no role chosen for account <id>`: another account's login signed in to the
  session, but this account has no role yet. `heph auth login` asks.
- A build fails when it runs `aws configure export-credentials` for a stored
  role
  (`… the role chosen at an earlier login; if it was removed, run heph auth login --rechoose …`):
  you no longer have the role.
  - `heph auth login` signs in again, finds that the account no longer offers the
    role, and asks again. It signs in because heph cannot tell a removed role
    from a revoked session: the CLI fails in both cases.
  - `--rechoose` asks again without a sign-in, whatever is stored.
- `… heph cannot ask (no terminal)`: there are several roles and no terminal. Set
  `HEPH_AWS_ROLE_<account_id>=<role>` for that one `heph auth login`, or
  `role` on the declaration.
- `you have no role in account <id> at <url>`: Identity Center lists no role
  for you in that account. Check `account_id`, or ask for access.
- `` `aws sso login …` refused its command line (exit 252): `--use-device-code` needs aws CLI 2.22.0 or later ``:
  upgrade the CLI that the tool provides.
- `cannot read the SSO token the aws CLI wrote`: the CLI wrote its token
  in a place or a shape that heph does not read. A CLI older than 2.22.0 is the
  usual cause.
- For everything else, use `heph auth status`, `heph auth explain //auth:aws`,
  and `ls ~/.heph/auth-state/*/` to see what the CLI wrote.

<!-- tested: crates/e2e/tests/e2e/credential_sso_account.rs; crates/bin-e2e/tests/auth_sso_account.rs; crates/plugin-aws/src/sso_account/tests.rs -->

### `heph.aws.sso_profile`

`sso_profile` reads a profile that already exists in an AWS config: your
`~/.aws/config`, or one the repository commits. Use it when the profile is
already there, or when the BUILD file can name the role. Otherwise use
[`sso_account`](#hephawssso_account), which needs no profile.

**`heph.aws.sso_profile(profile, tools, bin = "aws", ttl = None, login = None,
env = None, pass_env = ["AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE"])`**:
an AWS SSO (IAM Identity Center) profile. With `profile = "main"`,
`tools = "//tools:aws"`:

```python
heph.auth.exec(
    ["aws", "configure", "export-credentials", "--profile", "main", "--format", "process"],
    fields  = {"access_key_id": "AccessKeyId", "secret_access_key": "SecretAccessKey",
               "session_token": "SessionToken"},
    expires = "Expiration",
    kind    = "aws",
    login   = [["aws", "sso", "login", "--profile", "main"]],
    tools   = ["//tools:aws"],
    pass_env = ["AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE"],
    present = heph.aws.process(profile = "main"),  # unless `present` is given
)
```

`tools` is the exec's `tools` as given: one address or a list, in order. One of
them must provide the `aws` file that the command runs. One of them must also
provide each login argv[0]. So a login script goes there too: the script as a
tool target, or its interpreter.

Three optional arguments go straight to that exec, for a sign-in that does
more than `aws sso login --profile <profile>`. The function writes `login` and
`env` only when you set them. A call without them expands as above, and has the
same key.

- **`login`** replaces the default login. It takes what `heph.auth.exec`'s
  `login` takes: one argv, or a list of argvs that `heph auth login` runs in
  order. `login = []` declares none.
- **`env`** sets variables for the command and its `login`, as
  `heph.auth.exec`'s `env` does. `${workspace}` in a value is the workspace
  root. `PATH` is refused.
- **`pass_env`** hands host variables to the command by name, as
  `heph.auth.exec`'s `pass_env` does.
  - The default is the two variables that choose the files the CLI reads the
    profile from: `AWS_CONFIG_FILE` and `AWS_SHARED_CREDENTIALS_FILE`. So heph
    reads the files your shell selects, and the values of these variables key
    the stored session.
  - The default leaves out `AWS_PROFILE`, because the command passes
    `--profile`, which wins over it. It passes no variable that holds a key or a
    token.
  - A list replaces the default, and `pass_env = []` passes none. When `env` and
    `pass_env` both set a name, `env` wins.

This example is a workspace that commits its AWS config. A script writes the
`sso-session` and the profile into it, and picks the role on first login:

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

**`heph.aws.ecr_login(tools, registry = None, bin = "aws", ttl = "11h",
pass_env = [])`**:
the registry password of Amazon ECR.

- The token is valid for 12 hours and the CLI reports no expiry. So the default
  `ttl` makes heph acquire it again an hour early.
- `registry` (`<account>.dkr.ecr.<region>.amazonaws.com`) supplies `--region`.
  heph refuses any other host.
- The function sets no presentation. Set `present` on the credential to
  `heph.oci.docker([...])` (see [the `oci` plugin](oci.md)).
- `credentials = [<aws credential>]` gives the AWS identity that the command
  runs as.

With `registry = "111111111111.dkr.ecr.eu-west-1.amazonaws.com"`:

```python
heph.auth.exec(
    ["aws", "ecr", "get-login-password", "--region", "eu-west-1"],
    fields = {"username": heph.auth.literal("AWS")},
    kind   = "basic",   # the raw output is the password
    ttl    = "11h",
    tools  = ["//tools:aws"],
)
```

- **`pass_env`** hands host variables to the command by name, as
  `heph.auth.exec`'s `pass_env` does. A list names what to pass. When `env` and
  `pass_env` both set a name, `env` wins.
  - Its default is `[]`, unlike the default of `sso_profile`. The command runs as
    the identity of the credential in `credentials`. The `aws` presentation of
    that credential sets `AWS_CONFIG_FILE` and `AWS_PROFILE` for the command.
  - A host value for either of them would replace the value of that presentation.
    So heph refuses a `pass_env` that names a variable the credential presents,
    when the host sets it to another value.

### `heph.aws.process` and `heph.aws.web_identity`

Both are presentations, not sources: put them in `present`.

- **`heph.aws.process(profile = None, default = False)`** presents the
  credential as an AWS credential process. heph generates a config that names
  `heph __auth-helper aws …` as the profile's `credential_process`, and points
  `AWS_CONFIG_FILE` at it. The SDK calls the helper whenever it needs fresh
  material, so a run continues to work after the material expires.
- **`heph.aws.web_identity(role, session_name = "heph", profile = None,
  default = False)`** presents an OIDC token as an AWS web identity, with a
  `0600` token file.
  - Without `profile`, it sets the `AWS_WEB_IDENTITY_TOKEN_FILE`, `AWS_ROLE_ARN`
    and `AWS_ROLE_SESSION_NAME` variables.
  - With `profile`, it writes a web-identity section in the same generated
    config.
  - heph does not exchange the token. The SDK does, and it reads the token file
    again on every refresh.

`heph inspect functions` prints each function's full documentation.

### The `aws` presenter and the `aws` kind

| Presenter | How it is presented | Wire shape |
|---|---|---|
| `aws` | One config file per target, plus `AWS_CONFIG_FILE`. The file has one section per AWS credential (`[default]`, or `[profile <name>]` with `profile`), which names the helper as its `credential_process`. With `role`, the section is a web identity instead, and nothing calls heph back | JSON on stdout: `Version` (must be 1), `AccessKeyId`, `SecretAccessKey`, `SessionToken`, RFC 3339 `Expiration` |

The presenter reads `access_key_id` and `secret_access_key`. It also accepts each
under the AWS CLI's spelling. The `aws` kind is the plugin's. A source may
declare `kind = "aws"` once the workspace configures the plugin, as
`sso_profile`'s expansion does (see
[Material kinds](../CREDENTIALS.md#material-kinds-what-a-source-yields-meets-what-a-presenter-reads)).

### Two AWS accounts on one target

Give each AWS credential its own named profile. heph writes every AWS credential
of a target into **one** generated config, so it sets `AWS_CONFIG_FILE` once.
`heph.aws.process` and `heph.aws.web_identity` both take `profile`, and
`default = True` to be `[default]` as well.

The CI source writes a web-identity section (`role_arn`,
`web_identity_token_file`, `role_session_name`) into the same file. So the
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
# `//auth:env` (profile "env", default = True on both sources) is declared
# the same way.

# //svc/BUILD
target(
    name        = "push",
    driver      = "bash",
    credentials = ["//auth:ecr", "//auth:env"],
    tools       = ["//tools:terraform"],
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

- Every source of one credential presents the same AWS profiles. heph refuses a
  CI source on `[profile ecr]` beside a laptop source on `[default]` when it
  parses the credential. Otherwise one target would select a different section in
  each environment.
- Two credentials on one target may not claim one profile (`[default]`
  included). heph refuses that when it resolves the target's credentials, across
  every source's presentation. So a clash that only the laptop source would hit
  fails in CI too.
- A credential that presents an AWS identity through `env` counts as `[default]`.
  The variables are `AWS_ROLE_ARN`, `AWS_ACCESS_KEY_ID` and similar ones.
  `heph.aws.web_identity` without `profile` presents this way. The credential may
  not share a target with any other AWS credential. SDKs read those variables
  before any profile, so `aws --profile ecr` would use the identity in them. Give
  both credentials a `profile`.
- An `aws` helper may not present those variables in its own `env`.
- `AWS_PROFILE` is always set.
  - It is `default` when the target has one AWS credential, which is then
    `[default]` as well as its own profile. It is also `default` when some
    credential is `[default]`.
  - Otherwise it is `heph:no-default`, a name that no section has. So with
    several credentials, a tool that names no profile fails. It does not pick a
    credential, and it does not reach an identity that nothing declared.
- `AWS_SHARED_CREDENTIALS_FILE` points at an empty file beside the config, so
  `~/.aws/credentials` cannot replace a section.
- heph does not block instance metadata (IMDS) on a cloud runner. A tool that
  names no profile and ignores `AWS_PROFILE` can still reach the runner's role,
  so name the profile.

These rules are the `aws` plugin's claims (see "A presenter checks its own
config" under [Sources and presenters are plugin components](../CREDENTIALS.md#sources-and-presenters-are-plugin-components)).
Nothing in the host or in `auth` knows them.

### EKS

EKS needs no function. Its kubeconfig already names `aws eks get-token` as its
exec plugin, which signs with the presented profile. See
[GKE and EKS use no function](k8s.md#gke-and-eks-use-no-function) on the `k8s`
page.

## Recipes

Two AWS accounts on one target (Terraform) is
[above](#two-aws-accounts-on-one-target).

### One credential: SSO on a laptop, OIDC on GitHub Actions

<!-- tested: the profile rule, crates/e2e/tests/e2e/credential_claims.rs::every_source_of_a_credential_presents_the_same_aws_profiles; sso_account, crates/e2e/tests/e2e/credential_sso_account.rs::sso_account_login_picks_the_only_role -->
```python
# //auth/BUILD
aws = target(
    name    = "aws",
    driver  = "auth.credential",
    sources = [
        # GitHub Actions: the job's OIDC token; the AWS SDK assumes the role.
        heph.gh.actions_id_token(
            audience = "sts.amazonaws.com",
            present  = heph.aws.web_identity(
                role    = "arn:aws:iam::111111111111:role/ci-deploy",
                profile = "main",
                default = True,
            ),
        ),
        # Laptop: the developer's IAM Identity Center session, and their
        # role in the account, asked once.
        heph.aws.sso_account(
            account_id = "111111111111",
            start_url  = "https://acme.awsapps.com/start",
            sso_region = "eu-west-1",
            tools      = "//tools:aws",
            present    = heph.aws.process(profile = "main", default = True),
        ),
    ],
)

# //svc/BUILD
target(
    name        = "whoami",
    driver      = "bash",
    credentials = ["//auth:aws"],
    tools       = ["//tools:aws"],
    env         = {"AWS_REGION": "eu-west-1"},
    run         = "aws sts get-caller-identity --query Arn --output text > $OUT",
    out         = "arn.txt",
    cache       = False,   # the output names the identity
)
```

Both sources present `[profile main]` and `[default]`. heph refuses a chain whose
sources present different profiles.

A target with this one AWS credential sees it as `[default]` anyway.
`default = True` keeps it `[default]` on a target that also has other AWS
credentials, so a tool that names no profile works there (see
[What the target sees](#what-the-target-sees)).

On the laptop nothing goes in `~/.aws/config`: heph generates the AWS
config (see [`heph.aws.sso_account`](#hephawssso_account)). If everyone
has the same role, `role = "Developer"` skips the choice. If the profile
already exists, `heph.aws.sso_profile(profile = "main", …)` reads it
instead.

Signing in:

```sh
heph auth status                 # one row per credential; non-zero unless all are ok
heph auth login //auth:aws       # signs in with a device code, then picks the role
```

A build never signs in. If the CLI cannot renew the access token, the build fails
with
``credential //auth:aws needs a sign-in (aws.sso_account(from //tools:aws)): the SSO access token expired at … and cannot be renewed``
and the hint ``run `heph auth login //auth:aws` ``. Credentials that share one
SSO session sign in once per `heph auth login`.

`heph auth status` reports the account and role of each `sso_account` credential.
The role is the declared one, else the role stored for that account, else
`no role chosen`.

Under the table, it reports once the session that the accounts share:

- `token expires` is the `expiresAt` of the access token.
- `renewed on use` appears while the token file holds a refresh token whose client
  registration (`registrationExpiresAt`) has not ended.
- It never reports when the session ends: it prints `session end unknown`, and
  `--json` has no `session_expires`. The token file does not hold the end of the
  IAM Identity Center session. `registrationExpiresAt` is the end of the CLI's
  client registration, not of the session.

On Actions, the job needs the token permission. The role's trust policy must
accept GitHub's issuer (`token.actions.githubusercontent.com`) with
`aud` = `sts.amazonaws.com` and a `sub` condition that names the repository:

```yaml
permissions:
  id-token: write    # heph.gh.actions_id_token
  contents: read
steps:
  - uses: actions/checkout@v4
  - run: heph run //svc:whoami
```

`heph.gh.*` needs the [`gh` plugin](gh.md#setup) in `plugins:` too.

### Pushing to Amazon ECR

`ecr_login` runs `aws ecr get-login-password` as the AWS credential above,
and `heph.oci.docker` presents the password to every Docker-helper client.

<!-- tested: crates/e2e/tests/e2e/credential_vendor_functions.rs::ecr_login_yields_aws_and_the_password -->
```python
# //auth/BUILD
ECR = "111111111111.dkr.ecr.eu-west-1.amazonaws.com"

ecr = target(
    name    = "ecr",
    driver  = "auth.credential",
    sources = [heph.aws.ecr_login(tools = "//tools:aws", registry = ECR,
                                  credentials = ["//auth:aws"])],
    present = heph.oci.docker([ECR]),
)

# //app/BUILD: the registry driver, no CLI and no daemon
target(name = "push", driver = "oci.push", image = ":img",
       ref = "111111111111.dkr.ecr.eu-west-1.amazonaws.com/app:${image_hashout}",
       credentials = ["//auth:ecr"])

# or a CLI reading the same presentation (`//tools:crane`: see the oci page)
target(name = "promote", driver = "bash", tools = ["//tools:crane"],
       credentials = ["//auth:ecr"], cache = False,
       run = "crane copy 111111111111.dkr.ecr.eu-west-1.amazonaws.com/app:candidate "
             + "111111111111.dkr.ecr.eu-west-1.amazonaws.com/app:prod")
```

`aws ecr get-login-password` names no profile, so it uses `[default]`. When the
target has one AWS credential, that credential is `[default]`. A target with
several needs `default = True` on the one the CLI must use. Otherwise the command
fails with `The config profile (heph:no-default) could not be found`.

The repository must exist: ECR does not create one on push.
[The `oci` page](oci.md#recipes) has the docker/podman/skopeo variants.

### EKS with kubectl

`aws eks update-kubeconfig` writes a kubeconfig whose user runs
`aws eks get-token`. It holds no secret, so it is an ordinary output (see
[GKE and EKS use no function](k8s.md#gke-and-eks-use-no-function)):

<!-- tested (get-token through the presented profile, refreshed mid-run): crates/bin-e2e/tests/credential_vendor.rs::eks_option_b_with_fake_aws_and_plugin -->
```python
# //k8s/prod/BUILD
target(
    name        = "kubeconfig",
    driver      = "bash",
    credentials = ["//auth:aws"],
    tools       = ["//tools:aws"],
    out         = "kubeconfig",
    run         = "aws eks update-kubeconfig --name prod --region eu-west-1 --kubeconfig $OUT",
    # The endpoint and CA are the cluster's live state.
    cache       = {"max_age_local": "24h"},
)

target(
    name        = "deploy",
    driver      = "bash",
    credentials = ["//auth:aws"],
    tools       = ["//tools:aws", "//tools:kubectl"],   # kubectl runs `aws eks get-token`
    deps        = {"kubeconfig": ":kubeconfig", "manifests": [glob("manifests/*.yaml")]},
    run         = "kubectl --kubeconfig $SRC_KUBECONFIG apply -f manifests/",
    cache       = False,
)
```

`get-token` runs with the profile that the kubeconfig names: `AWS_PROFILE` in its
`env`, from `--profile` or the presented `AWS_PROFILE`. When the target has one
AWS credential, that credential is `[default]`. With several, make this one
`[default]` or pass `--profile main`.

Through `heph.aws.process`, `get-token` makes a new token when the old one
expires, so a long rollout continues to work. [The `k8s` page](k8s.md) says more
about kubeconfigs.

## Downloading S3 objects

`heph.aws.s3_object(...)` declares the download of one object. For a private
object, `heph.aws.s3_auth(...)` presents the credential that signs the request.

Private downloads need a heph release that has
[`heph.http_fetch.bearer`](../CREDENTIALS.md#hephhttp_fetchbearer). An older
heph loads the plugin, but its `http_fetch` cannot ask for a signature. Its
error suggests a netrc credential, which cannot sign either. Upgrade heph.

<!-- tested: which url and targets it declares, crates/plugin-aws/src/s3_object_tests.rs; which hosts are signed for, crates/plugin-aws/src/s3_tests.rs -->
```python
# //auth/BUILD
AWS_SOURCES = [
    # CI: the keys that aws-actions/configure-aws-credentials exports.
    heph.auth.env(
        fields = {
            "access_key_id": "AWS_ACCESS_KEY_ID",
            "secret_access_key": "AWS_SECRET_ACCESS_KEY",
            "session_token": "AWS_SESSION_TOKEN",
        },
    ),
    # Laptop: the SSO login.
    heph.aws.sso_account(
        account_id = "111111111111",
        start_url = "https://acme.awsapps.com/start",
        sso_region = "eu-west-1",
        tools = "//tools:aws",
    ),
]

# For targets that run the aws CLI.
target(
    name = "aws",
    driver = "auth.credential",
    sources = AWS_SOURCES,
    present = heph.aws.process(),
)

# For downloads.
target(
    name = "s3",
    driver = "auth.credential",
    sources = AWS_SOURCES,
    present = heph.aws.s3_auth(),
)

# //third_party/BUILD
heph.aws.s3_object(
    name = "model",
    uri = "s3://acme-artifacts/models/v7/model.bin",
    region = "eu-west-1",
    sha256 = "<sha256>",
    credentials = ["//auth:s3"],
)
```

Downloads need a credential target of their own, because a credential has one
presentation. `heph.aws.process` writes a config for the aws CLI, and heph's own
download does not read that config. The two targets share the source list, so
you sign in once. [The `aws` tool target](#the-aws-tool-target) declares
`//tools:aws`.

The identity needs `s3:GetObject` on the object. With `version_id` it needs
`s3:GetObjectVersion`. For an object encrypted with a KMS key it also needs
`kms:Decrypt` on that key.

### `heph.aws.s3_object`

It declares an `http_fetch` and, with `extract = True`, an `archive.extract`. It
returns the main target's address. These arguments are its own:

| Argument | Default | Meaning |
|---|---|---|
| `uri` | required | `s3://bucket/key`. Write the key as S3 lists it, not percent-encoded. A `%` is a `%`. |
| `region` | none | The bucket's AWS region. Required without `endpoint`, refused with it. |
| `endpoint` | none | The address of an [S3-compatible store](#an-s3-compatible-store). |
| `addressing` | `"path"` | With `endpoint` only. `"path"` puts the bucket in the path. `"virtual"` makes it the first label of the host. |
| `version_id` | none | One version of the object. `"null"` is refused, because S3 can replace that version. |
| `unpinned` | `False` | Says that the content cannot be pinned. This silences the warning about a missing `sha256` ([what that asserts](../CREDENTIALS.md#every-fetch)). |

It also takes these arguments of `heph.gh.release_asset`: `name`, `sha256`,
`extract`, `format`, `strip_components`, `include`, `support_files`,
`executable`, `max_bytes`, `max_entries`, `out`, `credentials` and `cache`.
[GH_RELEASES.md](../GH_RELEASES.md) and `heph inspect functions` describe them.

The file's own name is the last segment of the key. `credentials` takes one
credential. Without it the request is anonymous, and heph uses no identity of
the machine.

**Pin a private object with `sha256`.** `version_id` alone does not pin. It says
which bytes to ask for, and only `sha256` checks them. Without `sha256`, heph
caches what one identity received and gives it to all the others. If you do not
know the hash, leave `sha256` out on the first run. The warning prints it.

**A pinned private object goes to the remote cache.** Everyone who can read that
cache can read the object. `cache = {"remote": False}` keeps it on the machine.

### `heph.aws.s3_auth`

`heph.aws.s3_auth(endpoint = None, region = None)` is a presentation: put it in
`present`. Each request gets a signature of its own. heph never sends the secret
key and never writes it to a file. `s3_auth` also works for a plain `http_fetch`
of an S3 URL. It gives a target no variable and no file, so an `exec` or `bash`
target cannot use it.

- **Without `endpoint`** it signs for AWS's own S3 hosts, over `https`:
  `<bucket>.s3.<region>.amazonaws.com`, `s3.<region>.amazonaws.com/<bucket>`,
  and their `dualstack` and `s3-fips` forms. The host names the region. Only
  `s3.amazonaws.com` names none. For that host, set `region` when it is not
  `us-east-1`, the default.
- **With `endpoint`** it signs for that scheme, host and port. It also signs for
  that host with one more label before it, the bucket's name. `region` is the one
  the store signs for (default `us-east-1`).
  - Give the store a host of its own. An endpoint on an apex domain
    (`https://acme.dev`) also signs for each direct subdomain
    (`https://www.acme.dev`).
  - Only a loopback host may use `http`, and only with the bucket in the path.

A URL on any other host fails. heph never fetches it without the credential.

`region` and `endpoint` are in no cache key here, because they only scope the
signature ([the rule and this exception](../CREDENTIALS.md#the-rule-that-is-easiest-to-get-wrong)).
The object's URL is in the key.

### An S3-compatible store

On `s3_object`, `endpoint` says where the object is. On `s3_auth`, it says which
server the credential may sign for. When the store signs for a named region,
pass that region as `s3_auth(region = "...")`.

<!-- tested: crates/e2e/tests/e2e/s3_object.rs::s3_object_from_a_compatible_store -->
```python
# //auth/BUILD
target(
    name = "store",
    driver = "auth.credential",
    sources = [
        heph.auth.env(
            fields = {
                "access_key_id": "STORE_ACCESS_KEY_ID",
                "secret_access_key": "STORE_SECRET_ACCESS_KEY",
            },
        ),
    ],
    present = heph.aws.s3_auth(endpoint = "https://objects.acme.dev"),
)

# //third_party/BUILD
heph.aws.s3_object(
    name = "tool",
    uri = "s3://releases/tool.tar.gz",
    endpoint = "https://objects.acme.dev",
    sha256 = "<sha256>",
    credentials = ["//auth:store"],
    extract = True,
)
```

Export `STORE_ACCESS_KEY_ID` and `STORE_SECRET_ACCESS_KEY` in your shell on a
laptop. In CI, set them from the CI system's secrets.

**Pin with `sha256` here too.** On some stores the key pair or the signing
region selects the tenant, so one URL can name two objects. Neither is in the
cache key. With `sha256`, the wrong object fails.

| How stores differ | What to use |
|---|---|
| The bucket is in the path or in the host. | `addressing = "path"` (default with `endpoint`) or `"virtual"`. |
| The API is under a path (`https://host/storage/s3`). | `endpoint` may hold a path. The credential covers its origin. |
| The signing region is a fixed word or a real region, or the store ignores it. | `s3_auth(region = ...)`. With `endpoint` the default is `us-east-1`. |
| The store has a port, or uses plain http on loopback in development. | `endpoint` may hold a port. `http://` works on loopback only. |
| The store has no session token. | Leave `session_token` out: it is optional. |

### Limits

- **`cn-*`, `eusc-*` and the `iso` regions (`us-iso-*`, `us-isob-*`, …) need
  `endpoint`.** They are on other domains. Give both functions S3's address in
  that region, and give `s3_auth` the region. For `cn-north-1` the address is
  `https://s3.cn-north-1.amazonaws.com.cn`. For the others, take it from AWS's
  documentation.
- **Transfer Acceleration, VPC endpoint and access point hosts** are not
  supported, with or without `endpoint`.
- **An OIDC token cannot be the source.** Signing needs a key pair, and heph does
  not exchange the token for one. In CI, use the login step
  `aws-actions/configure-aws-credentials`, as above.
- **Do not set `x-amz-*` headers by hand** in the `headers` of an `http_fetch`
  that has an `s3_auth` credential. The signature does not cover them, so S3
  refuses the request.

### Troubleshooting S3 downloads

| What you see | What to do |
|---|---|
| `HTTP 403 AccessDenied`, and ``the target names no `credentials` `` | The object is private: add `credentials`. Check `uri` too: S3 also answers 403 for a missing key when the caller may not list the bucket. |
| `HTTP 403 AccessDenied` with a credential | The identity [may not read the object](#downloading-s3-objects), or the object does not exist. `heph auth explain //auth:s3` shows which source won. |
| `HTTP 403 InvalidAccessKeyId` | The server does not know the access key. The key was deleted, or it belongs to another store. `heph auth explain //auth:s3` shows which source won. |
| `HTTP 403 SignatureDoesNotMatch` | The secret key is wrong. With `endpoint`, the store may also sign for another region: set `s3_auth(region = ...)`. |
| `HTTP 403 RequestTimeTooSkewed` | The machine's clock is wrong. Correct it. |
| `HTTP 400 ExpiredToken` | The session expired. Sign in again with `heph auth login //auth:s3`. In CI, rerun the login step. |
| `HTTP 301 PermanentRedirect` or another 3xx | The bucket is in another region. Correct `region` on `s3_object`. |
| ``the credential's `region` is …, but the url's host … is in …`` | Remove `region` from `s3_auth`. The host names the region. |
| `the credential signs for …, not for …` | The credential does not cover the URL. Correct the URL, or the `endpoint` of `s3_auth`. |
| ``the credential did not answer with HTTP headers. A credential made for another tool cannot authenticate a fetch …`` | The credential is presented for the aws CLI. Declare a second one with the same `sources` and `present = heph.aws.s3_auth()`. |

## Remote cache

The plugin serves `s3://` (and Hadoop's `s3a://`) caches: Amazon S3, and any
S3-compatible store through the cache's `endpoint`.

```yaml
# .hephconfig
caches:
  shared:
    uri: s3://acme-heph-cache/main     # bucket, then the prefix the cache writes under
    region: eu-west-1
    credential: //auth:cache           # a cache that writes needs one (below)
```

The backend takes two options from the cache's entry, and refuses any other:

| Key | What it does |
|---|---|
| `endpoint` | The service to talk to instead of AWS, e.g. `https://<account>.r2.cloudflarestorage.com` or `http://minio.internal:9000`. An `http://` endpoint opts in to plaintext. |
| `region` | The region requests are signed for. |

Both win over the environment (`AWS_ENDPOINT_URL`, `AWS_REGION`), because the
repository's config says more specifically where its cache is.

### S3-compatible stores

<!-- tested (an s3:// cache with an http endpoint and a region, through the dlopened plugin): crates/bin-e2e/tests/cache_backend.rs::a_dlopened_backend_round_trips -->
```yaml
caches:
  shared:                       # MinIO, or anything else speaking S3
    uri: s3://heph/cache
    endpoint: http://minio.internal:9000
    region: us-east-1
    credential: //auth:cache
```

```yaml
caches:
  shared:                       # Cloudflare R2
    uri: s3://acme-heph-cache/main
    endpoint: https://<account-id>.r2.cloudflarestorage.com
    region: auto
    credential: //auth:cache
```

With an `endpoint`, requests are path-style (`<endpoint>/<bucket>/…`), which
both accept. The keys for R2 are the S3 access key pair of an R2 API token. The
cache signs with them through a `credential:`, like any other key (see
[Who signs: a credential](#who-signs-a-credential)).

### The `https://` hosts are claimed

With the plugin configured, heph refuses a cache written as `https://` on AWS's
S3 host when the engine starts. A plain HTTP cache would send unsigned requests
to it. The error gives the `s3://` form:

| Written as | Write it as |
|---|---|
| `https://s3.<region>.amazonaws.com/<bucket>/<path>`, `https://s3-<region>.amazonaws.com/<bucket>/<path>`, `https://s3-fips.<region>.amazonaws.com/<bucket>/<path>` (path style) | `s3://<bucket>/<path>` |
| `https://<bucket>.s3.<region>.amazonaws.com/<path>`, `https://<bucket>.s3-<region>.amazonaws.com/<path>` (virtual-hosted) | `s3://<bucket>/<path>` |
| an S3 host with no bucket in the path (`https://s3.amazonaws.com/`) | refused, with `s3://<bucket>/<path>` as the shape to use |

<!-- tested: crates/e2e/tests/e2e/cache_backend_plugin.rs::a_cloud_store_host_behind_https_is_refused_by_its_plugin -->

The plugin claims only AWS's S3 hosts:

- **Another S3-compatible store.** The backend knows the S3 protocol, not who
  serves it, so it recognises no other store's host. Write such a store as
  `s3://<bucket>/<path>` with its `endpoint` (see
  [S3-compatible stores](#s3-compatible-stores)). Over `https://` it is a plain
  HTTP cache.
- **Any other `amazonaws.com` host.** It is another AWS service and stays a plain
  HTTP cache. Examples are an API Gateway
  (`*.execute-api.<region>.amazonaws.com`) or a load balancer
  (`*.elb.amazonaws.com`) that serves a cache, even a load balancer whose name
  starts with `s3-`.
<!-- tested: crates/e2e/tests/e2e/cache_backend_plugin.rs::another_service_under_a_claimed_suffix_stays_an_http_cache -->

`heph tool plugin list` shows the claimed hosts under `aws.s3`. It prints one line
per suffix, with the host patterns claimed under it (`--json`:
`cache_backends[].https_hosts`).

The `s3://` form keeps the bucket and the path, not the region: add `region:`.

Without the plugin configured, such a URI is a plain HTTP cache, like any
`https://` one. Nothing refuses it at the start, and its requests go out
unsigned. A bucket that is not public answers 403 at the first lookup. heph then
turns the cache off for the run with an `authentication failed` warning. The
warning says that the cache has no `credential:` and names the plugin's scheme.
Configure the plugin, or write the cache as `s3://`.
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_https_refusal_hints_at_a_plugin_scheme -->

### Who signs: nobody, without a credential

A cache's `credential:` is the only thing that signs its requests. The
backend reads no identity of its own. It ignores:

- `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`;
- `~/.aws` profiles, SSO and `credential_process`;
- a web identity (`AWS_WEB_IDENTITY_TOKEN_FILE`, `AWS_ROLE_ARN`);
- the instance or container role.

So the identity that `aws-actions/configure-aws-credentials` exports into a job
does not sign the cache either.
<!-- tested: crates/plugin-aws/src/backend/tests.rs::an_uncredentialed_cache_sends_unsigned_requests_ignoring_ambient_credentials -->
<!-- tested: crates/plugin-aws/src/backend/tests.rs::s3_ambient_aws_credentials_never_reach_the_store -->
<!-- tested: crates/bin-e2e/tests/cache_backend.rs::a_dlopened_backend_round_trips -->

A cache with no `credential:` sends its requests unsigned. It can still read a
public bucket: give that cache `write: false`. A cache writes by default. heph
refuses one that writes with no `credential:` when the command starts, before any
target runs:

```
remote cache `shared` has `write: true` but no `credential:`, so its uploads would go out unsigned: to sign them, name an `auth.credential` target with `aws` material as `credential:` under the cache in .hephconfig, or set `write: false` on the cache to only read from it
```
<!-- tested: crates/bin-e2e/tests/cache_backend.rs::each_cloud_plugin_serves_its_scheme_to_a_strict_command -->

A private bucket refuses the first lookup of a read-only cache. heph then turns
the cache off for the rest of the run:

```
remote cache "shared": authentication failed (…); builds continue without it for the rest of this run. The cache has no `credential:`, so its requests are unsigned: to sign them, name an `auth.credential` target with `aws` material as `credential:` under the cache in .hephconfig
```
<!-- tested: crates/plugin-aws/src/backend/tests.rs::a_private_bucket_refusing_an_unsigned_cache_is_an_auth_failure -->
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_plugin_refusal_names_credential_and_the_kinds -->

Give the cache a credential, as in the next section.

### Where the store is: the environment

The backend reads where the bucket is and how to reach it from heph's
environment. It uses one namespace only, the most specific one that sets
anything:

1. `HEPH_CACHE_SHARED_*`: this cache only. The name is the cache's key in upper
   case, with `_` for each character that a shell variable cannot hold.
2. `HEPH_S3_*`: every `s3://` cache.
3. `AWS_*`, the usual AWS variables.

The suffix is the AWS name with or without its `AWS_` prefix:
`HEPH_S3_ENDPOINT_URL` and `HEPH_S3_AWS_ENDPOINT_URL` are one setting. The
settings say where the bucket is and how requests look:

- the region (`REGION`, `DEFAULT_REGION`) and the endpoint (`ENDPOINT_URL`);
- `BUCKET`, `VIRTUAL_HOSTED_STYLE_REQUEST`, `CHECKSUM_ALGORITHM`,
  `SKIP_SIGNATURE` and `REQUEST_PAYER`;
- server-side encryption (`SERVER_SIDE_ENCRYPTION`, `SSE_KMS_KEY_ID`);
- a few more of object_store's S3 settings, and its HTTP client options
  (`PROXY_URL`, `TIMEOUT`, `ALLOW_HTTP` and similar ones).

The cache's `endpoint` and `region` win over all of them. heph refuses a name
under `HEPH_S3_` that is not a setting. It does not ignore it.
<!-- tested: crates/plugin-aws/src/backend/tests.rs::s3_scoped_env_can_redirect_the_endpoint -->
<!-- tested: crates/plugin-aws/src/backend/tests.rs::config_endpoint_outranks_the_scoped_env -->

In heph's namespaces, some settings would choose who signs:
`HEPH_S3_ACCESS_KEY_ID`, `HEPH_S3_SECRET_ACCESS_KEY`, `HEPH_S3_SESSION_TOKEN`,
`HEPH_S3_ROLE_ARN`, `HEPH_S3_WEB_IDENTITY_TOKEN_FILE`,
`HEPH_S3_METADATA_ENDPOINT`, or the same under `HEPH_CACHE_<NAME>_`.

- On a cache with no `credential:`, heph refuses such a setting. Someone set it
  for heph on purpose, and heph does not read it. The cache is off from its first
  use, with a warning that names the variable:
  `` `HEPH_S3_ACCESS_KEY_ID` would choose who signs this cache's requests, and heph does not read it: only the credential the cache names (`credential:`) signs them. Unset it ``.
- On a cache with a `credential:`, heph ignores such a setting.
<!-- tested: crates/plugin-aws/src/backend/tests.rs::a_heph_signing_setting_without_a_credential_is_refused -->
<!-- tested: crates/plugin-aws/src/backend/tests.rs::s3_scoped_keys_without_a_credential_are_refused -->
<!-- tested: crates/e2e/tests/credential.rs::env_namespaces_are_read_by_the_plugin_not_core -->
<!-- tested: crates/plugin-aws/src/backend/tests.rs::a_credentialed_cache_signs_with_exactly_its_credential -->

### Who signs: a credential

With `credential:`, the cache signs with that credential's `aws` material
(`access_key_id`, `secret_access_key`, optional `session_token`). It reads
no identity from the environment. `endpoint` and `region` still apply. The
backend asks heph for the material on each request. So after heph renews a
session, the next request carries the new one.

```yaml
# .hephconfig
caches:
  shared:
    uri: s3://acme-heph-cache/main
    region: eu-west-1
    credential: //auth:cache
```

The laptop source is `heph.aws.sso_profile`, which yields `aws` material. The
CI source cannot be the web identity of `//auth:aws`. That yields an OIDC token
for the SDK to exchange, and the cache needs the key pair itself. Instead, heph
presents `//auth:aws` to the CLI, which exchanges the token and prints the key
pair:

```python
# //auth/BUILD
target(
    name    = "cache",
    driver  = "auth.credential",
    sources = [
        # GitHub Actions: //auth:aws presents the job's web identity, and the
        # CLI exchanges it for the role's session.
        heph.auth.exec(
            ["aws", "configure", "export-credentials", "--format", "process"],
            fields      = {"access_key_id": "AccessKeyId", "secret_access_key": "SecretAccessKey",
                           "session_token": "SessionToken"},
            expires     = "Expiration",
            kind        = "aws",
            tools       = ["//tools:aws"],
            credentials = ["//auth:aws"],
            when        = "env:GITHUB_ACTIONS",
        ),
        # Laptop: the developer's IAM Identity Center session.
        heph.aws.sso_profile(profile = "main", tools = "//tools:aws"),
    ],
    present = heph.aws.process(profile = "main"),
)
```

`present` is there for a target that names the credential. The cache reads
the material, not the presentation.

The role needs `s3:GetObject`, `s3:PutObject` and `s3:ListBucket` on the bucket.
For a role that only reads, set `write: false` on the cache. heph builds
`//tools:aws` locally, and never reads it from the cache that this credential
gives access to.

For R2 or MinIO keys kept as CI secrets, the source can be `env`. Its `fields`
map each `aws` field to the variable that holds it:

```python
# //auth/BUILD
target(
    name    = "r2",
    driver  = "auth.credential",
    sources = [heph.auth.env(
        fields = {"access_key_id": "R2_ACCESS_KEY_ID",
                  "secret_access_key": "R2_SECRET_ACCESS_KEY"},
        kind   = "aws",
    )],
    present = heph.aws.process(profile = "r2"),
)
```

```yaml
# the GitHub Actions step that runs heph
env:
  R2_ACCESS_KEY_ID: ${{ secrets.R2_ACCESS_KEY_ID }}
  R2_SECRET_ACCESS_KEY: ${{ secrets.R2_SECRET_ACCESS_KEY }}
```

Do not give a list of names, `heph.auth.env(["R2_ACCESS_KEY_ID", …])`. It yields
fields named after the variables in lower case (`r2_access_key_id`), which
are not `aws` fields.

The CI source names a credential of its own. So when its session expires, heph
cannot run it again under a target's lock. The cache skips that one operation,
and the next target that misses locally fetches the session again (see
[Remote caches](../CREDENTIALS.md#remote-caches)). heph runs the SSO source again
in place.

### Migrating from ambient credentials

In older versions, an `s3://` cache signed with the machine's own identity:
`AWS_*` keys, an `~/.aws` profile or SSO login, or the instance role. Such a cache
now sends its requests unsigned.

To keep the identity each machine already has, name a credential that asks the
host's `aws` CLI for it. Its first source is the keys that a CI job exports:

```python
# //auth/BUILD
target(
    name    = "cache",
    driver  = "auth.credential",
    sources = [
        heph.auth.env(
            fields = {"access_key_id": "AWS_ACCESS_KEY_ID",
                      "secret_access_key": "AWS_SECRET_ACCESS_KEY",
                      "session_token": "AWS_SESSION_TOKEN"},
            kind   = "aws",
        ),
        heph.auth.exec(
            ["aws", "configure", "export-credentials", "--format", "process"],
            fields   = {"access_key_id": "AccessKeyId", "secret_access_key": "SecretAccessKey",
                        "session_token": "SessionToken"},
            expires  = "Expiration",
            kind     = "aws",
            login    = [["aws", "sso", "login"]],
            pass_env = ["AWS_PROFILE", "AWS_CONFIG_FILE", "AWS_SHARED_CREDENTIALS_FILE",
                        "AWS_REGION", "AWS_DEFAULT_REGION",
                        "AWS_ROLE_ARN", "AWS_WEB_IDENTITY_TOKEN_FILE"],
        ),
    ],
    present = heph.aws.process(),
)
```

```yaml
# .hephconfig
caches:
  shared:
    uri: s3://acme-heph-cache/main
    region: eu-west-1
    credential: //auth:cache
```

The `exec` source finds the same identity as the CLI in your shell:

- the profile that `AWS_PROFILE` selects, in the files that `AWS_CONFIG_FILE` and
  `AWS_SHARED_CREDENTIALS_FILE` name;
- a web identity role;
- or the instance role.

The values of the variables it passes key the stored session, so when you change
the profile, heph fetches a new session.

`aws-actions/configure-aws-credentials` exports `AWS_ACCESS_KEY_ID`,
`AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`. The `env` source reads them under
the field names of the `aws` kind, with no other workflow step.

[Migrating a cloud cache from ambient credentials](../CREDENTIALS.md#migrating-a-cloud-cache-from-ambient-credentials)
has the workflow, the case of a long-lived key pair, and how to read the warning
when it still fails.

## Troubleshooting

- `heph auth status` says which credentials apply here.
  `heph auth explain //auth:aws` prints the whole chain: each source, why heph
  skipped it, and which one won. It also compares what the source yields with
  what the `aws` presenter accepts. `heph tool plugin list` shows whether `aws`
  (and `gh`, for the CI source) loaded.
- The plugin is not configured:

  ```
  auth/BUILD:3:18-36: heph.aws.sso_profile: no plugin named "aws"; plugins with functions: auth, fs, http_fetch, relocate.
  A plugin's functions exist once the workspace configures it: add its entry to `plugins:` in
  `.hephconfig`. See `heph inspect functions`
  ```
  <!-- tested: crates/e2e/tests/e2e/credential_vendor_functions.rs::a_vendor_function_without_its_plugin_names_the_entry_to_add -->

- `credential //auth:aws needs a sign-in (exec(aws from //tools:aws))`: the
  SSO session of an `sso_profile` expired. Run `heph auth login //auth:aws`.
  For `sso_account`, see [its own troubleshooting](#troubleshooting-sso_account).
- `` //app:use declares both //auth:a and //auth:b, and both present the AWS profile `shared` — give one of them another `profile` ``,
  or `` … both present as `[default]` … ``: two credentials on one target
  claim one section. Give each its own `profile`, and at most one
  `default = True`.
- `` sources[0] … claims … of `aws` and sources[1] … claims …. Every source of one credential makes the same claims of `aws` … ``:
  the CI and laptop sources present different profiles. Give both the same
  `profile` and `default`.
- `` //auth:web presents `AWS_ROLE_ARN` … ``: a credential that presents AWS
  variables (`heph.aws.web_identity` without `profile`) shares a target with
  another AWS credential. Give both a `profile`.
  <!-- tested: crates/e2e/tests/e2e/credential_claims.rs (all three) -->
- `The config profile (heph:no-default) could not be found` (from the CLI):
  the target has several AWS credentials, the tool names no profile, and none
  is `[default]`. Add `default = True` to one, or pass `--profile`.
- `` heph.aws.ecr_login: `registry` must be an ECR registry host, `<account>.dkr.ecr.<region>.amazonaws.com`, got "…" ``.
- `` AWS profile name `default`: leave `profile` out to present the credential as `[default]`, or pass `default = True` beside a named profile ``.
- On Actions without `id-token: write`, the OIDC source does not apply, so the
  chain goes on to the laptop source. That source then fails when it runs
  `aws configure export-credentials`, because a runner has no SSO profile.
  `heph auth explain` shows that heph skipped the OIDC source.
- An `s3://` cache without the plugin:

  ```
  remote cache `shared` uses the scheme `s3://`, which no configured plugin provides: add the plugin that provides `s3://` to `plugins:` in `.hephconfig` (its environment variables are read by that plugin once it is configured), or remove the cache `shared` from `caches:` (`heph tool plugin list` lists what each configured plugin provides; see "Who serves a cache's scheme" in docs/CREDENTIALS.md)
  ```
  <!-- tested: crates/bin-e2e/tests/cache_backend.rs::a_missing_backend_plugin_does_not_block_commands_that_use_no_cache -->

  `heph query` and `heph auth` leave the cache out with a warning instead;
  `heph run` and `heph validate` refuse to start.
- `` remote cache uri https://acme-heph-cache.s3.eu-west-1.amazonaws.com/main is a cloud object store's own host over https://, which a plain HTTP cache would reach without signing: write it as `s3://acme-heph-cache/main`, which the cache backend `aws.s3` serves … ``:
  write the `uri` as it says, and add `region:`.
- `` the cache takes aws material; the credential has no `access_key_id` (it yielded fields [token]) ``:
  the cache's credential yields another kind, such as a bearer token or the
  OIDC token a web identity presents. Use a source that yields the key pair,
  as in [Who signs: a credential](#who-signs-a-credential).
  <!-- tested: crates/plugin-aws/src/backend/tests.rs::a_cache_kind_must_fit_its_scheme -->
- `` unknown remote cache setting `HEPH_S3_…`: `HEPH_S3_` is heph's own namespace, and `…` is not a setting this store understands; remove it, or see the store's documentation for its settings ``:
  a misspelt variable.
  <!-- tested: crates/plugin-aws/src/backend/tests.rs::an_unknown_scoped_setting_is_rejected_by_name -->
- `` remote cache `shared` has `write: true` but no `credential:`, so its uploads would go out unsigned: … ``:
  a cache that writes must name a credential. Give it one, as in
  [Who signs: a credential](#who-signs-a-credential), or `write: false` to
  only read from a public bucket.
  <!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_writing_plugin_cache_is_refused_at_startup -->
- `` remote cache "shared": authentication failed (…); … The cache has no `credential:`, so its requests are unsigned: … ``:
  the bucket is private and the cache names no credential, so its requests
  are unsigned. `AWS_*` keys, a profile, an SSO login, a web identity
  and the instance role do not sign a cache. Give it a credential, as in
  [Who signs: a credential](#who-signs-a-credential).
  <!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_plugin_refusal_names_credential_and_the_kinds -->
- `` `HEPH_S3_ACCESS_KEY_ID` would choose who signs this cache's requests, and heph does not read it: only the credential the cache names (`credential:`) signs them. Unset it ``
  (or another signing setting under `HEPH_S3_` or `HEPH_CACHE_<NAME>_`):
  unset the variable, and give the cache a credential, such as the `env`
  source for R2 keys in [Who signs: a credential](#who-signs-a-credential).
  <!-- tested: crates/plugin-aws/src/backend/tests.rs::a_heph_signing_setting_without_a_credential_is_refused -->
- A `400` with `ExpiredToken`: S3's answer to an expired session token. heph
  turns the cache off for the run, as for any refused credential. The next run
  fetches the credential again.
