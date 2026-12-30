# The `aws` plugin

The `aws` plugin carries everything heph knows about AWS credentials: the
`aws` presenter (an AWS credential process, or a web identity, merged into one
generated config per target), the `aws` material kind (`access_key_id`,
`secret_access_key`, optional `session_token`), the `aws.sso_account` source
(an IAM Identity Center account heph signs in to itself), and the BUILD
functions `heph.aws.sso_account`, `heph.aws.sso_profile`, `heph.aws.ecr_login`,
`heph.aws.process` and `heph.aws.web_identity`. The credential model those
build on, the chain, the
generic sources and the presentation shapes, is in
[docs/CREDENTIALS.md](../CREDENTIALS.md).

## Setup

The plugin ships as its own cdylib, `heph-aws-plugin`. A workspace that calls
`heph.aws.*`, or presents through a `helper` naming `"aws"`, adds its manifest
to `plugins:` in `.hephconfig`:

```yaml
plugins:
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/heph-aws-plugin.json
    checksum: sha256:…   # pins the manifest; the manifest pins the cdylib
```

It is not built into heph. `<version>` is a heph release, and the
`checksum` is the content of the `heph-aws-plugin.json.sha256` asset that
release publishes beside the manifest. A local build is named with `path:` to
its manifest instead of `url:`.

`heph tool plugin list` lists it once it loads, with its functions
(`heph.aws.sso_profile`, …), and `heph inspect functions` prints each one's
documentation.

Without it, a BUILD file calling `heph.aws.*` is refused at evaluation, and a
consumer of a credential presenting through `aws` is refused before anything
is acquired (see [What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins)).

The `aws` CLI is never taken from the host: each function that runs it takes
`tools`, the tool targets you declare (`//tools:aws` below; one address or a
list), and `bin`, the CLI's file name in them.

### The `aws` tool target

The builtin `nix` driver gives the same pinned CLI on all three platforms
(it needs `nix` on the host):

```python
# //tools/BUILD
NIXPKGS = "github:NixOS/nixpkgs/<pinned commit>"

# One output, `aws`: what `tools` names.
target(name = "aws", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.awscli2"], programs = ["aws"])
```

Other ways:

- **The CLI already on heph's `PATH`** (a devenv shell, Homebrew):
  `tools = "//@heph/bin:aws"`, heph's host-binary target. Nothing is pinned:
  each machine runs the version it has.
- **A download.** AWS ships CLI v2 as an installer (a zip holding
  `aws/install` on Linux, a `.pkg` on macOS), not as one binary, so a
  download needs an install step per OS. `nix` avoids that.

## What the target sees

| Presentation | Environment | Files (`0600`, gone with the sandbox) |
|---|---|---|
| `heph.aws.process(...)` (the `sso_profile` default) | `AWS_CONFIG_FILE`, `AWS_SHARED_CREDENTIALS_FILE`, `AWS_PROFILE` | `aws-config`, one section per AWS credential, each `credential_process = heph __auth-helper aws …`; `aws-credentials`, empty |
| `heph.aws.web_identity(..., profile = …)` | the same three | `aws-config` with `role_arn`, `web_identity_token_file`, `role_session_name`; the token file |
| `heph.aws.web_identity(...)` without `profile` | `AWS_WEB_IDENTITY_TOKEN_FILE`, `AWS_ROLE_ARN`, `AWS_ROLE_SESSION_NAME` | the token file |

A target's one AWS credential is also `[default]`, whatever its `profile`,
and `AWS_PROFILE` is `default`: a tool that names no profile (`aws ecr
get-login-password`, a kubeconfig's `aws eks get-token`, an SDK with no
`profile` setting) reaches it. With several AWS credentials, `AWS_PROFILE`
is `default` only when one of them is `[default]` (`default = True` beside
`profile`), otherwise `heph:no-default`. The region is not a credential: set
`AWS_REGION` in the consumer's `env`, where it is hashed.

## Credentials

### `heph.aws.sso_account`

**`heph.aws.sso_account(account_id, start_url, sso_region, tools, role = None,
session = "heph", bin = "aws", ttl = None)`**, plus the shared `when`,
`credentials`, `present` and `hint`: an IAM Identity Center (AWS SSO) account,
with nothing in `~/.aws/config`. Nobody runs `aws configure sso`: heph writes
the AWS config itself, signs in, and asks for the role once. Use it when an
organisation shares accounts but each person has their own roles in them, so
the BUILD file cannot name the role.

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

1. It signs in to the session: `aws sso login --sso-session <session>
   --use-device-code`. The CLI prints a URL and a code, and opens a browser
   when it can. This is skipped while the cached SSO token has more than ten
   minutes left and works (`--force` signs in anyway): a token that looks
   fresh but fails, revoked at the portal say, is signed in to again. Ctrl-C
   here cancels the login (exit 130).
2. It picks the role. The first of these wins:
   - `role` on the declaration (nothing is listed or asked);
   - `HEPH_AWS_ROLE_<account_id>`, read by `heph auth login` only (a CI job
     or an agent with no terminal sets it once);
   - the role stored by an earlier login, unless the account no longer
     offers it;
   - the only role you have in the account (`aws sso list-account-roles`);
   - a prompt, on a terminal.

   With no terminal and several roles, it fails with exit 1, naming the roles
   and the variable; `--json` carries them as fields. Zero roles is refused:
   you have no access to that account. The answer is stored per person, so
   it is asked once.
3. It writes the account's AWS config.

A build never signs in or prompts. Each acquire runs `aws configure
export-credentials --profile heph --format process` against that config, and
yields kind `aws`, expiring when the role credentials do (one hour by
default). The CLI refreshes the SSO token itself until the session ends (the
organisation sets that, eight hours by default). After that a build fails with
the `heph auth login` hint.

`heph auth login --rechoose //auth:aws` asks for the role again without
signing in again. `heph auth status` shows the account, the role and where it
came from, and when the session's token expires.

Arguments:

- `account_id`: the 12-digit account. `start_url`: the access portal URL,
  `https://` only. The console's `…/start/#/` and `…/start` are the same
  sign-in. `sso_region`: the region of the Identity Center directory.
- `tools`, `bin`: as for every function here. **aws CLI 2.22.0 or later**:
  `--use-device-code` is from 2.22.0. An older CLI fails the login with a
  message saying so.
- `session` (default `heph`): the `[sso-session]` name. Accounts with the
  same `start_url`, `sso_region` and `session` share one sign-in: one device
  code covers all of them.
- `role`: skip the choice.
- `ttl`: an expiry for material the CLI reports none for.
- `present`: defaults to `heph.aws.process()`, the target's `[default]`.

Every argument is checked where it is written, so a 13-digit account, an
`http://` URL or a role with a newline fails evaluation, naming the argument.

#### What heph writes, and where

Everything lives under `~/.heph/auth-state/<digest>/`, one directory per
session (`start_url`, `sso_region`, `session`), mode `0700`. It is shared by
every checkout and workspace of the same user. Nothing is written to the
workspace or to `~/.aws`.

- `config/<hash>`: the generated AWS config, one file per account and role,
  written once:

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
- `home/`: the CLI's `HOME`. Its SSO token (`home/.aws/sso/cache/`) and its
  role-credential cache (`home/.aws/cli/cache/`) land here. A real sign-in
  clears the role cache, which the CLI keys by account and role, not by
  person. A build that was acquiring while the login ran can write the old
  identity's role credentials back after that clear, and they are served
  until they expire (accepted exemption X9 in
  [Credentials](../CREDENTIALS.md#sources-that-sign-in-themselves)).
- `choices.json`: the stored role per account. `meta.json`, `generation`:
  heph's own bookkeeping.

The CLI runs with `HOME` and `AWS_CONFIG_FILE` pointing there and the usual
acquire allowlist (`PATH`, `TMPDIR`, `LANG`, `LC_ALL`, `TERM`). Only the
login also gets the display variables (`DISPLAY`, `BROWSER`, …), so the CLI
can open a browser. An ambient `AWS_PROFILE` or `AWS_REGION` never reaches it.

`heph auth logout --all` deletes these directories (every session of this
user, for every checkout); `heph auth logout <addr>` deletes the one its
credential signs in through, which signs out every account behind that SSO
session. That is the sign-out: heph never runs `aws sso logout`. On a shared
or reused machine (a self-hosted runner), run `heph auth logout --all` at the
end of the job.

#### Proxies and CA bundles

`HTTPS_PROXY`, `HTTP_PROXY`, `NO_PROXY` (either case) and `AWS_CA_BUNDLE`
pass through from heph's environment to both the login and every acquire.
They choose the transport, never the identity, and are part of no key. Set them
in the environment heph runs in. The `ca_bundle` and proxy settings of
`~/.aws/config` are not read.

#### What it costs

- The first `heph auth login` asks for a device code even when you already
  have a valid session in `~/.aws`. The CLI's cache is under heph's state,
  not your home.
- Nothing in `~/.aws/config` applies: not `region`, not `ca_bundle`, not
  `cli_*` settings. Set `AWS_REGION` in the consumer's `env`, and the proxy
  and CA variables above in heph's environment.
- Declarations that share a session but name different `bin`s (two CLI
  versions, in two workspaces say) share one state, and so one CLI cache in
  whatever shape each CLI writes it. A mismatch fails loudly (the CLI errors
  or asks to sign in again); it never serves the wrong identity.
- The sign-in stays on disk, under `~/.heph/auth-state`, until `heph auth
  logout`: the SSO session's tokens (the refresh token included), the stored
  roles and the generated config. It survives reboots and is shared by every
  checkout. The state grows by a few KB per account and role.
- Accounts behind one SSO session share its sign-in, and heph keys each
  account's role credentials on that account's own login and on the
  session's. Choosing or re-choosing a role for one account
  (`--rechoose`) re-fetches that account's credentials only. A login that
  signs in again (the device-code flow ran, `--force`, a session that was
  signed out) or does not finish re-fetches every account's: it may have
  signed in someone else.
- A running heph (a long build, watch mode, the editor) keeps the
  credentials it already holds after a logout or a re-login, until they
  expire.
- A build acquiring while `heph auth login` signs in as someone else can
  leave the old identity's role credentials in the CLI's role cache, served
  until they expire (X9). Sign in while no build is running.

#### Troubleshooting `sso_account`

- `credential //auth:aws needs a sign-in (aws.sso_account(from //tools:aws)): not signed in`:
  never signed in on this machine, or logged out. Run `heph auth login //auth:aws`.
- `…: the SSO access token expired at <time> and cannot be renewed`: the
  token file holds no refresh token, or its client registration
  (`registrationExpiresAt`) ended, so the CLI cannot get a new access token.
  `heph auth login //auth:aws` signs in again.
- `…: no role chosen for account <id>`: signed in to the session (by another
  account's login), but no role for this one yet. `heph auth login` asks.
- A build fails running `aws configure export-credentials` for a stored role
  (`… the role chosen at an earlier login; if it was removed, run heph auth
  login --rechoose …`): the role was taken away. `heph auth login` signs in
  again (heph cannot tell a removed role from a revoked session: the CLI
  failed either way), notices the role is no longer offered and asks again.
  `--rechoose` asks again without signing in, whatever is stored.
- `… heph cannot ask (no terminal)`: several roles, no terminal. Set
  `HEPH_AWS_ROLE_<account_id>=<role>` for that one `heph auth login`, or
  `role` on the declaration.
- `you have no role in account <id> at <url>`: Identity Center lists no role
  for you in that account. Check `account_id`, or ask for access.
- `` `aws sso login …` refused its command line (exit 252): `--use-device-code` needs aws CLI 2.22.0 or later ``:
  upgrade the CLI the tool provides.
- `cannot read the SSO token the aws CLI wrote`: the CLI wrote its token
  somewhere or in a shape heph does not read. A CLI older than 2.22.0 is the
  usual cause.
- Everything else: `heph auth status`, `heph auth explain //auth:aws`, and
  `ls ~/.heph/auth-state/*/` to see what the CLI wrote.

<!-- tested: crates/e2e/tests/e2e/credential_sso_account.rs; crates/bin-e2e/tests/auth_sso_account.rs; crates/plugin-aws/src/sso_account/tests.rs -->

### `heph.aws.sso_profile`

`sso_profile` reads a profile that already exists in an AWS config: your
`~/.aws/config`, or one the repository commits. Use it when the profile is
already there, or when the role can be named in the BUILD file. Otherwise
[`sso_account`](#hephawssso_account) does without one.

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

`tools` is the exec's `tools` as given: one address or a list, in order.
The `aws` the command runs must be a file one of them provides, and so must
each login argv[0], so a login script goes there too: the script as a tool
target, or its interpreter.

Three optional arguments go straight to that exec, for a sign-in that does
more than `aws sso login --profile <profile>`. `login` and `env` are written
only when they are set, so a call without them expands, and keys, as above.

- **`login`** replaces the default login. It takes what `heph.auth.exec`'s
  `login` takes: one argv, or a list of argvs that `heph auth login` runs in
  order. `login = []` declares none.
- **`env`** sets variables for the command and its `login`, as
  `heph.auth.exec`'s `env` does. `${workspace}` in a value is the workspace
  root. `PATH` is refused.
- **`pass_env`** hands host variables to the command by name, as
  `heph.auth.exec`'s `pass_env` does. The default is the two that choose
  which files the CLI reads the profile from, `AWS_CONFIG_FILE` and
  `AWS_SHARED_CREDENTIALS_FILE`. So the files your shell selects are the
  ones heph reads, and their values key the stored session. `AWS_PROFILE` is
  left out: the command passes `--profile`, which wins over it. No variable
  holding a key or a token is passed. A list replaces the default, and
  `pass_env = []` passes none. `env` wins a name both set.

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

**`heph.aws.ecr_login(tools, registry = None, bin = "aws", ttl = "11h",
pass_env = [])`**:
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

- **`pass_env`** hands host variables to the command by name, as
  `heph.auth.exec`'s `pass_env` does. Unlike `sso_profile`'s, its default is
  `[]`: the identity the command runs as is the credential in `credentials`,
  whose `aws` presentation sets `AWS_CONFIG_FILE` and `AWS_PROFILE` for it. A
  host value passed for either would shadow that presentation, so heph
  refuses a `pass_env` naming a variable the credential presents, when the
  host sets it to another value. A list names what to pass; `env` wins a
  name both set.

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
- `AWS_PROFILE` is always set: `default` when the target has one AWS
  credential (it is then `[default]` as well as its own profile) or when some
  credential is `[default]`, otherwise `heph:no-default`, a name no section
  has, so with several credentials a tool that names no profile fails rather
  than pick one or reach an identity nothing declared.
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

Both sources present `[profile main]` and `[default]`; a chain whose sources
present different profiles is refused. A target with this one AWS credential
would see it as `[default]` anyway; `default = True` keeps it `[default]` on a
target that has other AWS credentials too, so a tool that names no profile
works there (see [What the target sees](#what-the-target-sees)).

On the laptop nothing goes in `~/.aws/config`: heph generates the AWS
config (see [`heph.aws.sso_account`](#hephawssso_account)). Where everyone
has the same role, `role = "Developer"` skips the choice. With a profile
that already exists, `heph.aws.sso_profile(profile = "main", …)` reads it
instead.

Signing in:

```sh
heph auth status                 # one row per credential; non-zero unless all are ok
heph auth login //auth:aws       # signs in with a device code, then picks the role
```

A build never signs in: with an access token the CLI cannot renew it fails with
``credential //auth:aws needs a sign-in (aws.sso_account(from //tools:aws)): the SSO access token expired at … and cannot be renewed``
and the hint ``run `heph auth login //auth:aws` ``. Credentials sharing one
SSO session sign in once per `heph auth login`.

`heph auth status` reports each `sso_account` credential's own account and
role (declared, else the role stored for that account, else `no role
chosen`), and the session its accounts share once, under the table. For the
session it reports the access token's `expiresAt` as `token expires`, and
`renewed on use` while the token file holds a refresh token whose client
registration (`registrationExpiresAt`) has not ended. It never reports when
the session ends (`session end unknown`, no `session_expires` in `--json`):
the IAM Identity Center session's end is not in the token file, and
`registrationExpiresAt` is the CLI's client registration, not the session.

On Actions, the job needs the token permission, and the role's trust policy
must accept GitHub's issuer (`token.actions.githubusercontent.com`) with
`aud` = `sts.amazonaws.com` and a `sub` condition naming the repository:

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

`aws ecr get-login-password` names no profile, so it uses `[default]`: the
target's one AWS credential is. A target with several needs `default = True`
on the one the CLI should use; otherwise it fails with `The config profile
(heph:no-default) could not be found`. The repository must exist: ECR does
not create one on push. [The `oci` page](oci.md#recipes) has the
docker/podman/skopeo variants.

### EKS with kubectl

`aws eks update-kubeconfig` writes a kubeconfig whose user runs `aws eks
get-token`. It holds no secret, so it is an ordinary output (see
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

`get-token` runs with the profile the kubeconfig names (`AWS_PROFILE` in its
`env`, from `--profile` or the presented `AWS_PROFILE`): the target's one AWS
credential is `[default]`; with several, make this one `[default]` or pass
`--profile main`. Through
`heph.aws.process` the token is re-minted when it lapses, so a long rollout
keeps working. [The `k8s` page](k8s.md) covers kubeconfigs further.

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

Both outrank the environment (`AWS_ENDPOINT_URL`, `AWS_REGION`), since the
repository's config is the more specific statement of where its cache lives.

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
both accept. R2's keys are an R2 API token's S3 access key pair; the cache
signs with them through a `credential:` (see
[Who signs: a credential](#who-signs-a-credential)), like any other key.

### The `https://` hosts are claimed

With the plugin configured, a cache written over `https://` on AWS's S3 host
is refused when the engine starts (a plain HTTP cache would reach it
unsigned), and the error gives the `s3://` form:

| Written as | Write it as |
|---|---|
| `https://s3.<region>.amazonaws.com/<bucket>/<path>`, `https://s3-<region>.amazonaws.com/<bucket>/<path>`, `https://s3-fips.<region>.amazonaws.com/<bucket>/<path>` (path style) | `s3://<bucket>/<path>` |
| `https://<bucket>.s3.<region>.amazonaws.com/<path>`, `https://<bucket>.s3-<region>.amazonaws.com/<path>` (virtual-hosted) | `s3://<bucket>/<path>` |
| an S3 host with no bucket in the path (`https://s3.amazonaws.com/`) | refused, with `s3://<bucket>/<path>` as the shape to use |

<!-- tested: crates/e2e/tests/e2e/cache_backend_plugin.rs::a_cloud_store_host_behind_https_is_refused_by_its_plugin -->

Only AWS's S3 hosts are claimed. The backend knows the S3 protocol, not who
serves it: no other S3-compatible store's host is recognised, so such a
store is written as `s3://<bucket>/<path>` with its `endpoint` (see
[S3-compatible stores](#s3-compatible-stores)); over `https://` it
is a plain HTTP cache. Any other `amazonaws.com` host, such as an API
Gateway (`*.execute-api.<region>.amazonaws.com`) or a load balancer
(`*.elb.amazonaws.com`) serving a cache, is another AWS service and stays a
plain HTTP cache, even a load balancer whose name starts with `s3-`.
<!-- tested: crates/e2e/tests/e2e/cache_backend_plugin.rs::another_service_under_a_claimed_suffix_stays_an_http_cache -->

`heph tool plugin list` shows the claimed hosts under `aws.s3`, one line per
suffix with the host patterns claimed under it (`--json`:
`cache_backends[].https_hosts`).

The rewrite keeps the bucket and the path, not the region: add `region:`.
Without the plugin configured, such a URI is a plain HTTP cache, as any
`https://` one is: nothing refuses it up front, its requests go out unsigned,
and a bucket that is not public answers 403 at the first lookup. The cache is
then turned off for the run with an `authentication failed` warning that says
the cache has no `credential:` and points at the plugin's scheme. Configure
the plugin, or write the cache as `s3://`.
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_https_refusal_hints_at_a_plugin_scheme -->

### Who signs: nobody, without a credential

A cache's `credential:` is the only thing that signs its requests. The
backend reads no identity of its own: not `AWS_ACCESS_KEY_ID`,
`AWS_SECRET_ACCESS_KEY` or `AWS_SESSION_TOKEN`, not `~/.aws` profiles, SSO or
`credential_process`, not a web identity (`AWS_WEB_IDENTITY_TOKEN_FILE`,
`AWS_ROLE_ARN`), and not the instance or container role. Such a variable in
the environment is ignored, so the identity
`aws-actions/configure-aws-credentials` exports into a job does not sign the
cache either.
<!-- tested: crates/plugin-aws/src/backend/tests.rs::an_uncredentialed_cache_sends_unsigned_requests_ignoring_ambient_credentials -->
<!-- tested: crates/plugin-aws/src/backend/tests.rs::s3_ambient_aws_credentials_never_reach_the_store -->
<!-- tested: crates/bin-e2e/tests/cache_backend.rs::a_dlopened_backend_round_trips -->

A cache with no `credential:` sends its requests unsigned. A public bucket
still reads; give that cache `write: false`. One that writes (the default)
with no `credential:` is refused when the command starts, before any target
runs:

```
remote cache `shared` has `write: true` but no `credential:`, so its uploads would go out unsigned: to sign them, name an `auth.credential` target with `aws` material as `credential:` under the cache in .hephconfig, or set `write: false` on the cache to only read from it
```
<!-- tested: crates/bin-e2e/tests/cache_backend.rs::each_cloud_plugin_serves_its_scheme_to_a_strict_command -->

A private bucket refuses a read-only cache's first lookup, and the cache is
off for the rest of the run:

```
remote cache "shared": authentication failed (…); builds continue without it for the rest of this run. The cache has no `credential:`, so its requests are unsigned: to sign them, name an `auth.credential` target with `aws` material as `credential:` under the cache in .hephconfig
```
<!-- tested: crates/plugin-aws/src/backend/tests.rs::a_private_bucket_refusing_an_unsigned_cache_is_an_auth_failure -->
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_plugin_refusal_names_credential_and_the_kinds -->

Give the cache a credential, as in the next section.

### Where the store is: the environment

The backend reads where the bucket is and how to reach it from heph's
environment, the most specific namespace that sets anything taking the store
alone:

1. `HEPH_CACHE_SHARED_*`: this cache only (the cache's key upper-cased, with
   anything a shell cannot spell as `_`);
2. `HEPH_S3_*`: every `s3://` cache;
3. the ambient `AWS_*`.

The suffix is the AWS name with or without its `AWS_` half:
`HEPH_S3_ENDPOINT_URL` and `HEPH_S3_AWS_ENDPOINT_URL` are one setting. The
settings it reads say where the bucket is and how requests look: the region
(`REGION`, `DEFAULT_REGION`), the endpoint (`ENDPOINT_URL`), `BUCKET`,
`VIRTUAL_HOSTED_STYLE_REQUEST`, `CHECKSUM_ALGORITHM`, `SKIP_SIGNATURE`,
`REQUEST_PAYER`, server-side encryption (`SERVER_SIDE_ENCRYPTION`,
`SSE_KMS_KEY_ID`), a few more of object_store's S3 settings, and its HTTP
client options (`PROXY_URL`, `TIMEOUT`, `ALLOW_HTTP` and the like). The
cache's `endpoint` and `region` outrank all of them. A name under `HEPH_S3_`
that is no setting is refused, not ignored.
<!-- tested: crates/plugin-aws/src/backend/tests.rs::s3_scoped_env_can_redirect_the_endpoint -->
<!-- tested: crates/plugin-aws/src/backend/tests.rs::config_endpoint_outranks_the_scoped_env -->

A setting that would choose who signs is refused in heph's namespaces on a
cache with no `credential:`: `HEPH_S3_ACCESS_KEY_ID`,
`HEPH_S3_SECRET_ACCESS_KEY`, `HEPH_S3_SESSION_TOKEN`, `HEPH_S3_ROLE_ARN`,
`HEPH_S3_WEB_IDENTITY_TOKEN_FILE`, `HEPH_S3_METADATA_ENDPOINT`, or the same
under `HEPH_CACHE_<NAME>_`. It was set for heph on purpose, and heph does not
read it. The cache is off from its first use, with a warning naming the
variable (`` `HEPH_S3_ACCESS_KEY_ID` would choose who signs this cache's
requests, and heph does not read it: only the credential the cache names
(`credential:`) signs them. Unset it ``). On a cache with a `credential:`,
such a setting is ignored.
<!-- tested: crates/plugin-aws/src/backend/tests.rs::a_heph_signing_setting_without_a_credential_is_refused -->
<!-- tested: crates/plugin-aws/src/backend/tests.rs::s3_scoped_keys_without_a_credential_are_refused -->
<!-- tested: crates/e2e/tests/credential.rs::env_namespaces_are_read_by_the_plugin_not_core -->
<!-- tested: crates/plugin-aws/src/backend/tests.rs::a_credentialed_cache_signs_with_exactly_its_credential -->

### Who signs: a credential

With `credential:`, the cache signs with that credential's `aws` material
(`access_key_id`, `secret_access_key`, optional `session_token`) and reads
no identity from the environment; `endpoint` and `region` still apply. The
material is asked of heph on each request, so a session heph renewed is the
one the next request carries.

```yaml
# .hephconfig
caches:
  shared:
    uri: s3://acme-heph-cache/main
    region: eu-west-1
    credential: //auth:cache
```

The laptop half is `heph.aws.sso_profile`, which yields `aws` material. The
CI half cannot be `//auth:aws`'s web identity, which yields an OIDC token
for the SDK to exchange: the cache needs the key pair itself. The CLI makes
the exchange and prints it, with `//auth:aws` presented to it:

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

`present` is there for a target that names the credential; the cache reads
the material, not the presentation. The role needs `s3:GetObject`,
`s3:PutObject` and `s3:ListBucket` on the bucket (`write: false` on the
cache for a role that only reads). `//tools:aws` is built locally, never read
from the cache this credential unlocks.

For R2 or MinIO keys kept as CI secrets, the source can be `env`, with
`fields` mapping each `aws` field to the variable it is read from:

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

A list of names, `heph.auth.env(["R2_ACCESS_KEY_ID", …])`, would yield
fields named after the variables in lower case (`r2_access_key_id`), which
are not `aws` fields.

The CI source names a credential of its own, so when its session lapses it
cannot be re-run under a target's lock: the cache sits out that one
operation, and the next target that misses locally fetches it again (see
[Remote caches](../CREDENTIALS.md#remote-caches)). The SSO source is re-run in
place.

### Migrating from ambient credentials

An `s3://` cache that signed with the machine's own identity (`AWS_*` keys,
an `~/.aws` profile or SSO login, the instance role) now goes out unsigned.
To keep signing with the identity each machine already has, name a
credential that asks the host's `aws` CLI for it, with the keys a CI job
exports as a first source:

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

The `exec` source finds the profile `AWS_PROFILE` selects, in the files
`AWS_CONFIG_FILE` and `AWS_SHARED_CREDENTIALS_FILE` name, a web identity
role, or the instance role, as the CLI would in your shell. The values it
passes key the stored session, so switching profile fetches a fresh one.
`aws-actions/configure-aws-credentials` exports `AWS_ACCESS_KEY_ID`,
`AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`, which the `env` source
reads under the `aws` kind's field names, with no other workflow step. The
workflow, a long-lived key pair, and how to read the warning when it still
fails are in
[Migrating a cloud cache from ambient credentials](../CREDENTIALS.md#migrating-a-cloud-cache-from-ambient-credentials).

## Troubleshooting

- `heph auth status` says which credentials apply here; `heph auth explain
  //auth:aws` prints the whole chain: each source, why it was skipped, which
  won, and what it yields against what the `aws` presenter accepts.
  `heph tool plugin list` shows whether `aws` (and `gh`, for the CI half) loaded.
- The plugin is not configured:

  ```
  auth/BUILD:3:18-36: heph.aws.sso_profile: no plugin named "aws"; plugins with functions: auth, fs, relocate.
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
  the CI and laptop halves present different profiles. Give both the same
  `profile` and `default`.
- `` //auth:web presents `AWS_ROLE_ARN` … ``: a credential presenting AWS
  variables (`heph.aws.web_identity` without `profile`) shares a target with
  another AWS credential. Give both a `profile`.
  <!-- tested: crates/e2e/tests/e2e/credential_claims.rs (all three) -->
- `The config profile (heph:no-default) could not be found` (from the CLI):
  the target has several AWS credentials, the tool names no profile, and none
  is `[default]`. Add `default = True` to one, or pass `--profile`.
- `` heph.aws.ecr_login: `registry` must be an ECR registry host, `<account>.dkr.ecr.<region>.amazonaws.com`, got "…" ``.
- `` AWS profile name `default`: leave `profile` out to present the credential as `[default]`, or pass `default = True` beside a named profile ``.
- On Actions, a missing `id-token: write` leaves the OIDC source
  inapplicable, so the chain falls to the laptop source, which then fails
  running `aws configure export-credentials` (no SSO profile on a runner).
  `heph auth explain` shows the OIDC source skipped.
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
  went out unsigned. `AWS_*` keys, a profile, an SSO login, a web identity
  and the instance role do not sign a cache. Give it a credential, as in
  [Who signs: a credential](#who-signs-a-credential).
  <!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_plugin_refusal_names_credential_and_the_kinds -->
- `` `HEPH_S3_ACCESS_KEY_ID` would choose who signs this cache's requests, and heph does not read it: only the credential the cache names (`credential:`) signs them. Unset it ``
  (or another signing setting under `HEPH_S3_` or `HEPH_CACHE_<NAME>_`):
  unset the variable, and give the cache a credential, such as the `env`
  source for R2 keys in [Who signs: a credential](#who-signs-a-credential).
  <!-- tested: crates/plugin-aws/src/backend/tests.rs::a_heph_signing_setting_without_a_credential_is_refused -->
- A `400` with `ExpiredToken`: S3's answer to an expired session token. It
  turns the cache off for the run like any refused credential; the next run
  fetches the credential again.
