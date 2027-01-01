# The `gcp` plugin

The `gcp` plugin holds everything heph knows about Google Cloud credentials:

- The `gcp` presenter: the executable credential source of an `external_account`
  file.
- The BUILD function `heph.gcp.access_token`: gcloud's own login as a source.
- The BUILD functions `heph.gcp.token_env`, `heph.gcp.workload_identity` and
  `heph.gcp.gcs_auth`: presentations.
- The BUILD function
  [`heph.gcp.gcs_object`](#downloading-cloud-storage-objects): a download.

[docs/CREDENTIALS.md](../CREDENTIALS.md) describes the credential model under
them: the chain, the generic sources and the shapes of a presentation.

## Setup

The plugin ships as its own cdylib, `plugin-gcp`. A workspace needs it if it
calls `heph.gcp.*`, or presents through a `helper` that names `"gcp"`. Add its
manifest to `plugins:` in `.hephconfig`:

```yaml
plugins:
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/plugin-gcp.json
    checksum: sha256:…   # pins the manifest; the manifest pins the cdylib
```

The plugin is not built into heph. `<version>` is a heph release. The
`checksum` is the content of the `plugin-gcp.json.sha256` asset, which that
release publishes beside the manifest. For a local build, use `path:` to its
manifest instead of `url:`.

Once the plugin loads, `heph tool plugin list` lists it with its functions
(`heph.gcp.access_token`, …). `heph inspect functions` prints the documentation
of each function. The CI recipes below also call `heph.gh.actions_id_token`, which
needs the [`gh` plugin](gh.md#setup) in `plugins:` too.

Without the plugin, heph refuses:

- a BUILD file that calls `heph.gcp.*`, at evaluation;
- a consumer of a credential that presents through `gcp`, before it acquires
  anything (see [What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins)).

heph never takes `gcloud` from the host. `heph.gcp.access_token` takes two
arguments for it:

- `tools`: the tool targets you declare, as one address or a list
  (`//tools:gcloud` below).
- `bin`: the file name of the CLI in them.

A GKE deploy also has `gke-gcloud-auth-plugin` and `kubectl` as tools (see the
[`k8s` page](k8s.md#gke-and-eks-use-no-function)).

### The `gcloud` tool targets

The builtin `nix` driver gives the same pinned SDK on all three platforms. It
needs `nix` on the host. nixpkgs ships the SDK without its optional
components. `withExtraComponents` adds `gke-gcloud-auth-plugin` to it:

```python
# //tools/BUILD
NIXPKGS = "github:NixOS/nixpkgs/<pinned commit>"

# The SDK with the GKE auth plugin. The parentheses matter: each entry of
# `packages` is spliced into a nix list, where `f [ x ]` unparenthesized is
# two elements.
GCLOUD = ("(pkgs.google-cloud-sdk.withExtraComponents"
          + " [ pkgs.google-cloud-sdk.components.gke-gcloud-auth-plugin ])")

target(name = "gcloud", driver = "nix", nixpkgs = NIXPKGS,
       packages = [GCLOUD], programs = ["gcloud"])
target(name = "gke-gcloud-auth-plugin", driver = "nix", nixpkgs = NIXPKGS,
       packages = [GCLOUD], programs = ["gke-gcloud-auth-plugin"])
target(name = "kubectl", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.kubectl"], programs = ["kubectl"])
```

Declare one target per program. A `nix` target with several `programs` has one
output group per program, and a consumer would have to name each as
`//tools:gcloud|gcloud`. Both SDK targets build the same nix expression, so
`gke-gcloud-auth-plugin` runs inside the SDK it shipped with.

Other ways:

- **The CLI already on heph's `PATH`** (a devenv shell, Homebrew):
  use `tools = "//@heph/bin:gcloud"`, heph's target for a host binary. Nothing is
  pinned: each machine runs the version it has.
- **A download.** Google ships the SDK as one tarball per platform
  (`google-cloud-cli-<version>-<os>-<arch>.tar.gz`).
  `gcloud components install` installs its components, so a download needs an
  install step. `nix` avoids that.

## What the target sees

| Presentation | Environment | Files (`0600`, gone with the sandbox) |
|---|---|---|
| `heph.gcp.token_env()` (`adc = True`, the default) | `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`; `GOOGLE_APPLICATION_CREDENTIALS`, naming the authorized-user document; `GOOGLE_OAUTH_ACCESS_TOKEN`, `GOOGLE_CREDENTIALS`, `GOOGLE_CLOUD_KEYFILE_JSON` and `GCLOUD_KEYFILE_JSON`, empty | `access-token`, the bare access token, rewritten ahead of expiry; `gcp-adc-endpoint.json`, the document, whose `token_url` is `http://127.0.0.1:<port>/token` of the token endpoint heph serves for the run |
| `heph.gcp.token_env(adc = False)` | `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`, `GOOGLE_OAUTH_ACCESS_TOKEN` | `access-token`, as above |
| `heph.gcp.workload_identity(audience, impersonate)` | `GOOGLE_APPLICATION_CREDENTIALS`, `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`, both naming the document | `token`, the OIDC subject token; `adc`, an `external_account` document whose `credential_source.file` is `token` |
| `{"helper": {"presenter": "gcp", "audience": …, "impersonate": …}}` | the same two, plus `GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES=1` | `gcp-adc.json`, an `external_account` document whose `credential_source.executable` runs `heph __auth-helper gcp`, so the SDK asks for a fresh subject token whenever it needs one |

The two `external_account` forms differ only in where the subject token comes
from:

- The file form holds the token the run started with. heph rewrites the file
  before the token expires, like any presented file.
- The helper form calls heph back.

heph does not exchange the token. With both forms, the SDK exchanges it at
`https://sts.googleapis.com/v1/token`. With `impersonate`, both documents name
`https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/<impersonate>:generateAccessToken`.

The project, region and zone are not credentials. `CLOUDSDK_CORE_PROJECT`,
`CLOUDSDK_COMPUTE_REGION`, `CLOUDSDK_COMPUTE_ZONE`, `GOOGLE_CLOUD_PROJECT` and
`GCLOUD_PROJECT` select content, and nothing about a credential reaches a
cache key. So a presentation must not set them, and heph refuses a presenter that
declares one when it loads. Set them in the consumer's `env`, where they are
hashed, or pass `--project`.

A process has one application default credential. So a target holds at most
one credential that presents it: `workload_identity`, the `gcp` helper, or
`token_env()` without `adc = False`. heph refuses two when it parses the target,
and the error names both.
<!-- tested: crates/e2e/tests/e2e/credential_claims.rs::two_gcp_credentials_on_one_target_are_refused_naming_both -->

## Credentials

### `heph.gcp.access_token`

**`heph.gcp.access_token(tools, bin = "gcloud", ttl = None, login = None,
env = None, config_helper = True, pass_env = ["CLOUDSDK_ACTIVE_CONFIG_NAME",
"CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE", "CLOUDSDK_CONFIG",
"CLOUDSDK_CORE_ACCOUNT"])`**: gcloud's own
login as a bearer token.

It runs `gcloud config config-helper --format=json --min-expiry=15m`, not
`gcloud auth print-access-token`, which prints a cached token with no expiry.
gcloud returns a cached token, so a fixed age would be longer than its real life.
`config-helper` reports the real end in `credential.token_expiry`, the key that
kubectl's old gcp auth provider read.

The `ttl` applies only when that key is missing. This happens when gcloud itself
was given a bare token (`auth/access_token_file`, `CLOUDSDK_AUTH_ACCESS_TOKEN`).
Neither gcloud nor heph knows the age of such a token, so heph counts the `ttl`
from its fetch.

`--min-expiry=15m` (gcloud 205.0.0 or later) makes gcloud refresh a cached
token with less than 15 minutes left. By default gcloud refreshes only in the
last 5 minutes, but heph refreshes a token up to 6.5 minutes before its end.
Without the flag:

- a refresh would get the same token back;
- a token fetched with 5 minutes left would expire while its target waits for a
  sandbox or cpu. The run would fail with
  `credential //auth:gcp expired while //app:x waited to start`.

With the flag, every token heph fetches has 15 minutes or more left. gcloud still
refreshes once per token, and a token is valid for an hour.

With `tools = "//tools:gcloud"`:

```python
heph.auth.exec(
    ["gcloud", "config", "config-helper", "--format=json", "--min-expiry=15m"],
    fields  = {"token": "credential.access_token"},
    expires = "credential.token_expiry",
    kind    = "bearer",
    ttl     = "45m",
    login   = [["gcloud", "auth", "login"]],
    tools   = ["//tools:gcloud"],
    pass_env = ["CLOUDSDK_ACTIVE_CONFIG_NAME",
                "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE", "CLOUDSDK_CONFIG",
                "CLOUDSDK_CORE_ACCOUNT"],
)
```

`tools` is the exec's `tools` as given: one address or a list, in order. One of
them must provide the `gcloud` file that the command runs. One of them must also
provide each login argv[0].

`config-helper` is a hidden gcloud command: gcloud does not document it, and
does not promise to keep it. If a gcloud release removes or changes it, the
source fails. heph never changes to another command on its own.
**`config_helper = False`** declares the documented
`gcloud auth print-access-token` instead:

```python
heph.gcp.access_token(
    tools         = "//tools:gcloud",
    config_helper = False,   # gcloud's hidden config-helper is gone or broken
)
```

which is

```python
heph.auth.exec(
    ["gcloud", "auth", "print-access-token"],
    kind  = "bearer",
    ttl   = "5m",
    login = [["gcloud", "auth", "login"]],
    tools = ["//tools:gcloud"],
    pass_env = ["CLOUDSDK_ACTIVE_CONFIG_NAME",
                "CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE", "CLOUDSDK_CONFIG",
                "CLOUDSDK_CORE_ACCOUNT"],
)
```

`print-access-token` prints the bare token and no expiry. So heph assumes that the
token lives for `ttl`: **5 minutes** from its fetch, unless you set `ttl`.

- The default is short on purpose. `print-access-token` returns gcloud's cached
  token, of any age, and gcloud refreshes it only in its last 5 minutes. So 5
  minutes is the only life that every returned token is sure to have.
- With a `ttl` that is too long, heph would present a token that the server
  already refuses.
- The short `ttl` costs a `gcloud` call about every 2.5 minutes while a run lasts,
  because heph refreshes ahead.
- `config_helper` is part of the declaration. When you change it, heph acquires
  the credential again once.
<!-- tested: crates/e2e/tests/e2e/credential_vendor_functions.rs::gcp_access_token_without_config_helper_reads_print_access_token -->

Three optional arguments go straight to that exec, for a sign-in that is not
`gcloud auth login` into the user's own `~/.config/gcloud`. The function writes
`login` and `env` only when you set them. A call without them expands as above,
and has the same key.

- **`login`** replaces the default login. It takes what `heph.auth.exec`'s
  `login` takes: one argv, or a list of argvs that `heph auth login` runs in
  order. `login = []` declares none.
- **`env`** sets variables for the command and its `login`, as
  `heph.auth.exec`'s `env` does. `${workspace}` in a value is the workspace
  root. `PATH` is refused.
- **`pass_env`** hands host variables to the command by name, as
  `heph.auth.exec`'s `pass_env` does.
  - The default is the four variables that choose the gcloud configuration, the
    account and the credentials that the command reads:
    - `CLOUDSDK_CONFIG`: the configuration directory;
    - `CLOUDSDK_ACTIVE_CONFIG_NAME`: a named configuration in it;
    - `CLOUDSDK_CORE_ACCOUNT`: one of its accounts;
    - `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`: a credentials file that gcloud
      reads in place of a login. `google-github-actions/auth` sets it.
  - So heph reads the login that your shell selects. The values of these
    variables key the stored token, so heph never serves a token fetched under
    one configuration under another.
  - The default leaves out `CLOUDSDK_CORE_PROJECT`, because a token belongs to an
    account, not a project. It also leaves out every variable that holds or names
    a token.
  - A list replaces the default, and `pass_env = []` passes none. When `env` and
    `pass_env` both set a name, `env` wins.
  <!-- tested: crates/e2e/tests/credential.rs::{gcp_access_token_passes_the_hosts_gcloud_config_by_default, gcp_access_token_passes_the_hosts_credential_file_override_by_default, gcp_access_token_with_an_empty_pass_env_passes_nothing} -->

gcloud keeps its logins and its active account in its configuration
directory. `CLOUDSDK_CONFIG` moves that directory, so a workspace can keep
its own sign-in separate from the user's other gcloud work.
`CLOUDSDK_CORE_ACCOUNT` picks one of its accounts:

```python
heph.gcp.access_token(
    tools = "//tools:gcloud",
    env   = {"CLOUDSDK_CONFIG": "${workspace}/.gcloud",  # gitignored
             "CLOUDSDK_CORE_ACCOUNT": "deployer@acme.com"},
)
```

`heph auth login` then runs `gcloud auth login` with the same variables. So
gcloud writes the login to `.gcloud`, and the command reads it from there.

With workforce identity federation, the user signs in through the company's
identity provider, not a Google account. Such a login passes the login
configuration of the pool. For a remote shell, `--no-browser` prints a command
that finishes the sign-in on a machine with a browser:

```python
heph.gcp.access_token(
    tools = "//tools:gcloud",
    login = [["gcloud", "auth", "login", "--no-browser",
              "--login-config=/etc/gcloud/workforce-login.json"]],
)
```

`gcloud iam workforce-pools create-login-config` writes that file. Every machine
must have the file at that path. heph passes the arguments of a login argv as
given, and replaces `${workspace}` only in `env` values.

### `heph.gcp.token_env`

**`heph.gcp.token_env(adc = True)`** is a presentation, not a source: put it
in `present`. It gives an OAuth access token to gcloud, to Terraform and to every
Google client library. The token has kind `bearer`, which `heph.gcp.access_token`
yields. `adc = True` is the default, so `token_env()` is this presentation:

```python
{
    "files":  {"access-token": "${token}"},
    "env":    {"CLOUDSDK_AUTH_ACCESS_TOKEN_FILE": "${file:access-token}"},
    "helper": {"presenter": "gcp.adc"},
}
```

- `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` is gcloud's `auth/access_token_file`
  property. Every property `<section>/<name>` is also
  `CLOUDSDK_<SECTION>_<NAME>`.
  - gcloud uses the token in that file and ignores the active account. So
    `gcloud` itself runs as the credential. So does every tool that asks gcloud
    for its token, as `gke-gcloud-auth-plugin` does by default (see
    [GKE and EKS use no function](k8s.md#gke-and-eks-use-no-function)).
  - heph writes the file when the target starts, from material that is at least
    the skew margin (`min(60s, lifetime/2)`) from its end. heph then rewrites it
    before it expires (see
    [Refresh ahead](../CREDENTIALS.md#refresh-ahead-files-rewritten-before-they-expire)).
    So a `gcloud` command that starts late in a long run reads a valid token.
- The `gcp.adc` helper gives the token to Application Default Credentials (ADC)
  through a token endpoint that heph serves during the run (see
  [Laptop: Application Default Credentials](#laptop-application-default-credentials)).
  - `GOOGLE_APPLICATION_CREDENTIALS` names a document that refreshes from this
    endpoint. It comes first in ADC's search, before the developer's own
    `application_default_credentials.json`.
  - When a token expires during the run, heph refreshes it when the library asks.

The presentation reads `${token}` and nothing else. heph checks the kind that a
source yields against what the presentation reads. So it refuses a source that
yields an `id_token` or an `aws` key pair.

ADC is the default because the Google client libraries ignore
`GOOGLE_OAUTH_ACCESS_TOKEN`. If a presentation sets only that variable, a library
in the target uses ADC's own search. It then runs as the developer's
`application_default_credentials.json`, not as the credential, and gives no
error.

**`GOOGLE_OAUTH_ACCESS_TOKEN` is presented empty.** It is the `access_token` of
the google provider of Terraform (and OpenTofu), which the provider prefers over
ADC. The provider never renews it. With it set, a laptop apply would still fail
when its token expires, although heph's token endpoint could renew the token.
Without it, the provider uses ADC, finds heph's document, and renews the token
during the apply.

The provider reads three more variables before ADC, each a credential document:
`GOOGLE_CREDENTIALS`, `GOOGLE_CLOUD_KEYFILE_JSON` and `GCLOUD_KEYFILE_JSON`. The
helper presents all four variables empty, which the provider takes as unset. The
target could inherit a value for one of them through its `env`, `pass_env`,
`runtime_pass_env` or a producer's `transitive` env. Such a value clashes with the
presented one, and heph refuses it. Otherwise it would win over heph with no
error.

heph does not present `GOOGLE_IMPERSONATE_SERVICE_ACCOUNT`. A target can
impersonate another service account on top of the identity heph presents. That is
the target's own choice, set in its `env`.

Code in the target that reads `GOOGLE_OAUTH_ACCESS_TOKEN` directly sees an empty
value. Make it read the file that `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` names, which
heph keeps fresh, or use ADC.

heph still presents `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`. gcloud prefers it over
anything ADC finds, but its token does renew: heph rewrites the file before it
expires, and gcloud reads it again. No client library reads it, nor does
Terraform.

Written by hand, the helper is `{"presenter": "gcp.adc"}` and takes no
setting. heph refuses any other key when it parses the credential.
<!-- tested: crates/e2e/tests/e2e/credential_vendor_functions.rs::gcp_adc_hand_written_helper_serves_the_token -->

**`heph.gcp.token_env(adc = False)`** serves nothing. It is only the template:
the token file and the variable:

```python
{
    "files": {"access-token": "${token}"},
    "env":   {"CLOUDSDK_AUTH_ACCESS_TOKEN_FILE": "${file:access-token}",
              "GOOGLE_OAUTH_ACCESS_TOKEN":       "${token}"},
}
```

Pass it when the consumer cannot use the token endpoint:

- **It runs in a container.** A container with a network of its own has its
  own `127.0.0.1` and cannot reach the endpoint on the host's. Only host
  networking on a daemon that runs on this host (`--network=host` on Linux)
  shares the host's loopback. heph refuses a run whose runner says it cannot
  reach the listener, and the error names `adc = False`. The `oci` container
  runner says so unless both conditions hold. devenv's runner does not.
- **Its client library is older than `external_account_authorized_user`**
  (2023). Go's `golang.org/x/oauth2` before v0.13.0 refuses the document.
  The [table](#laptop-application-default-credentials) has the versions.

It has these limits:

- heph sets the variable once and never renews it. The Terraform google provider
  reads it when it starts and says it cannot renew these tokens.
- A gcloud token lives for an hour, and `config-helper` can return one that is up
  to 45 minutes old. So a Terraform apply has between 15 minutes and an hour. An
  apply that runs longer fails with an expired token.
- A client library ignores the variable and uses the developer's own ADC (unset
  on CI).

heph still renews the file as above.

**Upgrading.** In older versions, `token_env()` was byte for byte what
`token_env(adc = False)` is, so `token_env(adc = False)` has the resolution key
that `token_env()` had. The key of the default changed once when ADC became the
default. heph acquires a credential that presents `token_env()` again on its next
run.

An API that bills a quota project to a user token may answer 403, although the
developer's own ADC file works. That file often holds `quota_project_id`. The
document that heph presents holds none, because the billing project is the
target's choice, not the credential's. Set `GOOGLE_CLOUD_QUOTA_PROJECT` in the
target's `env`.

### `heph.gcp.workload_identity`

**`heph.gcp.workload_identity(audience, impersonate = None)`** is a
presentation. It presents an OIDC token as Google workload identity federation.

- It writes a `0600` token file, and the `external_account` document that
  consumers of Application Default Credentials read.
- `GOOGLE_APPLICATION_CREDENTIALS` and `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`
  both name the document, so gcloud's own login and ADC are one credential.
- `audience` is the full audience of the pool provider
  (`//iam.googleapis.com/projects/…`).
- Pass `impersonate` when the service does not accept a federated identity
  directly.

The `gcp` presentations carry a *subject token* for workload identity
federation. So their source must yield `id_token`, as the CI source
`heph.gh.actions_id_token` does. `heph.gcp.access_token` yields `bearer`, so heph
refuses a credential that pairs it with a `gcp` presentation.

`heph inspect functions` prints each function's full documentation.

### The `gcp` presenter

| Presenter | How it is presented | Wire shape |
|---|---|---|
| `gcp` | an `external_account` file whose `credential_source.executable` names the helper, plus `GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES=1` | JSON on stdout: `version`, `success`, `token_type`, the token, `expiration_time` |
| `gcp.adc` | `GOOGLE_APPLICATION_CREDENTIALS`, which names `gcp-adc-endpoint.json`, an `external_account_authorized_user` document. Its `token_url` is `/token` on a listener that heph opens on `127.0.0.1` for the run, and its `refresh_token` is the run's secret. Terraform's four credential variables, empty | `POST /token` answers a refresh that carries the run's secret: `access_token`, `expires_in`, `token_type: Bearer`. Every other path is a 404 |

The `gcp` presenter must set `GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES=1`. No
Google SDK runs an executable credential source without it. If you write the
document by hand and forget the variable, the error comes from the SDK, not from
heph.

### GKE

GKE needs no function: its kubeconfig already names `gke-gcloud-auth-plugin`.
[GKE and EKS use no function](k8s.md#gke-and-eks-use-no-function) on the `k8s`
page has the laptop and CI chain for a GKE deploy. It also says what
`gke-gcloud-auth-plugin` needs from the sandbox.

## Recipes

### One credential: `gcloud auth login` on a laptop, workload identity on GitHub Actions

<!-- tested: the laptop half, crates/e2e/tests/e2e/credential_vendor_functions.rs::gcp_token_env_with_adc_serves_the_token; the kind pairing, crates/e2e/tests/e2e/credential_kinds.rs::vendor_kind_matching. The two-source chain against Google is untested. -->
```python
# //auth/BUILD
PROVIDER = "projects/123456789012/locations/global/workloadIdentityPools/ci/providers/github"

gcp = target(
    name    = "gcp",
    driver  = "auth.credential",
    sources = [
        # GitHub Actions: the job's OIDC token, exchanged by Google's SDKs
        # (and gcloud) for the deploy service account's token.
        heph.gh.actions_id_token(
            audience = "https://iam.googleapis.com/" + PROVIDER,
            present  = heph.gcp.workload_identity(
                audience    = "//iam.googleapis.com/" + PROVIDER,
                impersonate = "deploy@acme-prod.iam.gserviceaccount.com",
            ),
        ),
        # Laptop: the developer's own gcloud login.
        heph.gcp.access_token(tools = "//tools:gcloud", present = heph.gcp.token_env()),
    ],
)
```

The two `audience`s are different strings on purpose:

- The one on `actions_id_token` is the `aud` that GitHub writes into the token. A
  pool provider created without `--allowed-audiences` accepts only its own
  resource name with `https:`.
- The one on `workload_identity` is what the SDK sends to Google's STS: the
  provider's resource name with `//`.

`impersonate` names the service account for which the SDK exchanges the federated
token. Most Google APIs accept a federated principal directly. Cloud Run, kubectl
from inside GKE and HCP Terraform need a service account.

The sources present differently, and heph allows that. The CI source writes an
`external_account` document, the laptop source an access token. A consumer must
be able to read both presentations. gcloud, Terraform's google provider and a
Google client library can.

`heph.gcp.token_env()` defaults to `adc = True`, so the laptop source also
presents Application Default Credentials. It sets a
`GOOGLE_APPLICATION_CREDENTIALS` document that refreshes from a token endpoint
heph serves for the run (see
[`heph.gcp.token_env`](#hephgcptoken_env) and
[Client libraries](#client-libraries-application-default-credentials)).

Signing in on a laptop:

```sh
heph auth status                 # one row per credential; non-zero unless all are ok
heph auth login //auth:gcp       # runs `gcloud auth login` from //tools:gcloud
```

`heph.gcp.access_token` reads gcloud's user login (`gcloud auth login`), not
Application Default Credentials (`gcloud auth application-default login`).
A build never signs in. If the login expired, the build fails with
`credential //auth:gcp needs a sign-in (exec(gcloud from //tools:gcloud))` and
the hint ``run `heph auth login //auth:gcp` ``.

On Google's side, run these once per project. They are real `gcloud` commands, and
`acme` is the GitHub organization:

```sh
gcloud iam workload-identity-pools create ci --location=global
gcloud iam workload-identity-pools providers create-oidc github \
  --location=global --workload-identity-pool=ci \
  --issuer-uri=https://token.actions.githubusercontent.com \
  --attribute-mapping=google.subject=assertion.sub,attribute.repository=assertion.repository \
  --attribute-condition="assertion.repository_owner == 'acme'"
gcloud iam service-accounts add-iam-policy-binding deploy@acme-prod.iam.gserviceaccount.com \
  --role=roles/iam.workloadIdentityUser \
  --member="principalSet://iam.googleapis.com/projects/123456789012/locations/global/workloadIdentityPools/ci/attribute.repository/acme/app"
```

The pool belongs to a project number (`123456789012`), not a project ID.

On Actions, the job needs the token permission and nothing else. heph fetches the
OIDC token and writes the document, so `google-github-actions/auth` is not
needed:

```yaml
permissions:
  id-token: write    # heph.gh.actions_id_token
  contents: read
steps:
  - uses: actions/checkout@v4
  - run: heph run //deploy:upload
```

**A deploy that outlives the token.** On Actions, heph rewrites the OIDC token in
the `token` file before it expires. Google's SDKs read the file again when they
exchange again. To make the SDK ask for a fresh token itself, present the CI
source through the `gcp` helper instead:

<!-- tested (the helper document, refreshed mid-run by a fake gke-gcloud-auth-plugin): crates/bin-e2e/tests/credential_vendor.rs::gke_option_b_with_fake_gcloud_and_plugin -->
```python
heph.gh.actions_id_token(
    audience = "https://iam.googleapis.com/" + PROVIDER,
    present  = {"helper": {"presenter": "gcp",
                           "audience": "//iam.googleapis.com/" + PROVIDER,
                           "impersonate": "deploy@acme-prod.iam.gserviceaccount.com"}},
),
```

### gcloud and Terraform as the consumer

<!-- tested (gcloud re-reading the refreshed token file mid-run, and, under `adc = False`, the variable staying a snapshot): crates/e2e/tests/e2e/credential_refresh_ahead.rs::token_env_file_is_refreshed_ahead_during_a_long_run -->
```python
# //deploy/BUILD
target(
    name        = "upload",
    driver      = "bash",
    credentials = ["//auth:gcp"],
    tools       = ["//tools:gcloud"],
    deps        = {"site": "//site:dist"},
    env         = {"CLOUDSDK_CORE_PROJECT": "acme-prod"},
    run         = "gcloud storage cp --recursive $SRC_SITE gs://acme-site/",
    cache       = False,
)

target(
    name        = "apply",
    driver      = "bash",
    credentials = ["//auth:gcp"],
    tools       = ["//tools:terraform"],
    env         = {"GOOGLE_CLOUD_PROJECT": "acme-prod"},
    run         = "terraform apply -auto-approve",
    cache       = False,
)
```

gcloud runs as the credential in both places:

- On a laptop it uses `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`, which it reads again. So
  a long `gcloud` command that starts late in the run gets a valid token.
- On Actions it uses `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`.

Terraform's google provider also does:

- On a laptop it finds `GOOGLE_OAUTH_ACCESS_TOKEN` empty, so it uses Application
  Default Credentials. It then reaches heph's token endpoint and renews during the
  apply.
- On a laptop under `token_env(adc = False)`, it reads that variable instead,
  once, when it starts. An apply that outlives that token fails with an expired
  token (see [`heph.gcp.token_env`](#hephgcptoken_env)).
- On Actions it reads the `external_account` document through
  `GOOGLE_APPLICATION_CREDENTIALS` and renews on its own.

Declare `//tools:terraform` like the gcloud tool, with `pkgs.terraform`, or with
`pkgs.opentofu` and `programs = ["tofu"]`.

### GKE with kubectl

`gcloud container clusters get-credentials` writes a kubeconfig, at the path
in `KUBECONFIG`, whose user runs `gke-gcloud-auth-plugin`. It holds the
cluster's endpoint and CA but no secret, so it is an ordinary output (see
[GKE and EKS use no function](k8s.md#gke-and-eks-use-no-function)):

<!-- tested (the laptop half, under `adc = False`, whose token file is the default's: gke-gcloud-auth-plugin asking gcloud, which reads the presented token file): crates/bin-e2e/tests/credential_vendor.rs::gke_option_b_with_access_token_and_token_env -->
```python
# //k8s/prod/BUILD
target(
    name        = "kubeconfig",
    driver      = "bash",
    credentials = ["//auth:gcp"],
    tools       = ["//tools:gcloud", "//tools:gke-gcloud-auth-plugin"],
    env         = {"CLOUDSDK_CORE_PROJECT": "acme-prod"},
    out         = "kubeconfig",
    run         = "KUBECONFIG=$OUT gcloud container clusters get-credentials prod --region europe-west1",
    # The endpoint and CA are the cluster's live state.
    cache       = {"max_age_local": "24h"},
)

target(
    name        = "deploy",
    driver      = "bash",
    credentials = ["//auth:gcp"],
    # kubectl runs gke-gcloud-auth-plugin, which asks gcloud for the token.
    tools       = ["//tools:kubectl", "//tools:gcloud", "//tools:gke-gcloud-auth-plugin"],
    deps        = {"kubeconfig": ":kubeconfig"},
    run         = "kubectl --kubeconfig $SRC_KUBECONFIG apply -f manifests/",
    cache       = False,
)
```

`gke-gcloud-auth-plugin` asks `gcloud` for its token by default, so `gcloud`
is a tool of the deploy too. gcloud reads the presented token file on a laptop,
and the presented `external_account` document on Actions.

With `--internal-ip` or `--dns-endpoint`, `get-credentials` writes the private or
DNS endpoint instead. [The `k8s` page](k8s.md) says more about kubeconfigs,
including a laptop deploy that must outlast the token.

### Client libraries: Application Default Credentials

Google's client libraries (Go `cloud.google.com/go/...`, Python
`google-cloud-*`, the Java and Node libraries) find their credential through
Application Default Credentials, which reads `GOOGLE_APPLICATION_CREDENTIALS`.
On Actions, `heph.gcp.workload_identity` points it at the `external_account`
document. The library does the exchange (and the impersonation) itself, and
nothing in the code changes:

```python
# //itest/BUILD
target(
    name        = "bucket-itest",
    driver      = "bash",
    credentials = ["//auth:gcp"],
    tools       = ["//tools:go"],
    env         = {"GOOGLE_CLOUD_PROJECT": "acme-staging"},
    run         = "go test ./itest/...",
    cache       = False,
)
```

### Laptop: Application Default Credentials

No ADC file type holds a bare access token. So on a laptop, a presentation of
one (`token_env(adc = False)`) sets nothing that ADC reads.

Every Google client library uses ADC. So do Terraform's google provider and
`gke-gcloud-auth-plugin --use_application_default_credentials`. ADC takes the
first credential it finds, in this order:

1. The file that `GOOGLE_APPLICATION_CREDENTIALS` names.
2. The well-known file, `~/.config/gcloud/application_default_credentials.json`,
   which `gcloud auth application-default login` writes. An unset `HOME` does not
   hide it. Go then uses the home of the passwd entry (`user.Current()`), and
   Python's `expanduser` and Java's `user.home` do the same.
3. The GCE metadata server.

Two other ways are worse. `heph.auth.passthrough` of `~/.config/gcloud` would give
the developer's refresh token to every target. With no presentation, the library
runs as the developer's own login and gives no error.
`heph.gcp.token_env()` puts heph first in that order:

<!-- tested: crates/e2e/tests/e2e/credential_vendor_functions.rs::gcp_token_env_with_adc_serves_the_token -->
```python
# //auth/BUILD
target(
    name    = "gcp",
    driver  = "auth.credential",
    sources = [
        heph.gcp.access_token(
            tools   = "//tools:gcloud",
            present = heph.gcp.token_env(),
        ),
    ],
)

# //itest/BUILD
target(
    name        = "bucket-itest",
    driver      = "bash",
    credentials = ["//auth:gcp"],
    tools       = ["//tools:go"],
    # The project is content: no credential carries it.
    env         = {"GOOGLE_CLOUD_PROJECT": "acme-staging"},
    run         = "go test ./itest/...",
    cache       = False,
)
```

During the run, heph serves a token endpoint on `127.0.0.1`, on a port that the
kernel picks. It presents `GOOGLE_APPLICATION_CREDENTIALS`, which names a `0600`
`external_account_authorized_user` document:
`{"type": "external_account_authorized_user", "client_id": "heph",
"client_secret": "heph-listener", "refresh_token": "<secret>", "token_url":
"http://127.0.0.1:<port>/token"}`.

- To refresh, a library sends a `POST` with
  `grant_type=refresh_token&refresh_token=<secret>` to the endpoint. The endpoint
  answers the access token and its remaining life.
- heph makes the `<secret>` for this run's listener. A request without it gets a
  401. heph checks this before it fetches the token, so such a request refreshes
  nothing.
- The endpoint answers `POST /token` and nothing else: every other path is a 404.
- heph does not support a client that only knows the GCE metadata server
  (`GCE_METADATA_HOST`).

**Why heph is first.** The document is number 1 in ADC's order, so ADC never reads
the developer's own `application_default_credentials.json` (number 2). The run
uses the credential that the chain declares, on every laptop. It does not matter
if the owner of the laptop once ran `gcloud auth application-default login`.

Other places can also set `GOOGLE_APPLICATION_CREDENTIALS`:

- **The target's `env`, `pass_env`, `runtime_pass_env` or a producer's
  `transitive` env.** The value clashes with the presented one. heph refuses it
  and names the variable. Otherwise it would win with no error.
- **The declared environment of a runner.** heph puts the target's presented
  variables over it, so heph's value wins.
- **A runner whose own program sets the variable again** after heph passes on the
  environment. heph cannot see this. Examples are a `wrap` runner over
  `nix develop` or `devenv shell` whose shell defines it, or a container whose
  entrypoint exports it. Such a runner has a fingerprint, so every machine runs
  the same way, but as the runner's identity, not the declared one. Keep
  `GOOGLE_APPLICATION_CREDENTIALS` out of it.

heph answers each token request from the credential's current material. When the
token has expired, heph runs the source again first, as the helper socket does. So
a long test or apply renews its token. No refresh token or other long-lived
secret reaches the target. gcloud itself still reads the token file.

Every library reads that document and accepts a plain-http loopback
`token_url`. None validates the URL. This comes from the source of each library:

| Library | Since | Fields it requires | Refresh request | Response read |
|---|---|---|---|---|
| Go `golang.org/x/oauth2/google` | v0.13.0 (Terraform's provider pins v0.38.0) | `client_id`, `client_secret`, `refresh_token`, `token_url`, all non-empty | `POST` form `grant_type=refresh_token&refresh_token=…`, client id and secret as HTTP Basic | `access_token`, `expires_in` (a missing one expires at once), optional `refresh_token` |
| Go `cloud.google.com/go/auth` | (Terraform's provider pins v0.24.1) | the same four | the same | the same |
| Python `google-auth` | | the same four, to refresh | the same, Basic auth when `client_id` is set | `access_token`, `expires_in` (required), optional `refresh_token` |
| Java `google-auth-library` | | the same four, non-blank | the same | `access_token` and `expires_in` required, optional `refresh_token` |
| Node `google-auth-library` | | none checked up front | the same, Basic auth when both are present | `access_token`, `expires_in`, optional `refresh_token` |

No library requires `universe_domain` (it defaults to `googleapis.com`), and none
sends a `scope`: each uses the returned token as it is. Leave
`GOOGLE_AUTH_TRUST_BOUNDARY_ENABLED` unset. Otherwise Python looks up a trust
boundary, for which the document has no audience.

The endpoint does not answer a project ID. The project selects whose data a tool
reads, so it is content, never part of a credential (see
[the contract](../CREDENTIALS.md#the-contract)). Set the project in the
target's own `env`: `GOOGLE_CLOUD_PROJECT` for the client libraries and
Terraform, `CLOUDSDK_CORE_PROJECT` for gcloud. A library that needs a project
and finds none says so.

**Who can read the token while the run lasts.** The token endpoint answers
only a request that carries the secret. The secret is only in the presented
document, a `0600` file. A local process that cannot read that file cannot
get the token from the endpoint. These can read it:

- the target, and anything it runs or gives the document to;
- another process of the same user, because the file belongs to the user.

The limits of the endpoint:

- The helper socket checks the caller's uid. A TCP port cannot, so the secret is
  the only check of the caller.
- heph checks the secret before it fetches the token. A request without the secret
  never starts a refresh of the credential, and gets its answer at once.
- Any local process can still hold the listener's 32 connections, so that the run
  cannot get its token.
- heph refuses a request whose `Host` is not `127.0.0.1:<port>`. So it also refuses
  a web page that rebinds its own name to 127.0.0.1.
- heph closes the port when the run ends, is cancelled or times out.

**Containers.** A target in a container with a network of its own cannot
reach the host's `127.0.0.1`. So the listener does not work there, and neither
does a helper presentation. Before the command starts, heph asks the target's
runner whether its process reaches the listener. If the runner says no, heph
**refuses the run**. The error names the credential, the address, the runner and
its reason. It then gives the solution: present a container's credential with
`token_env(adc = False)`, which serves nothing (see
[`heph.gcp.token_env`](#hephgcptoken_env)).

An `oci.runner` reaches the listener only when both of these hold:

- Its `run_args` give the container the host's network
  (`run_args = ["--network=host"]`).
- Its Docker daemon runs on this host, rootful. That is a Linux host's own daemon.
  It is not a rootless one, and not Docker Desktop's, whose host network is the
  network of its VM.

devenv's runner reaches the listener, and so does a target with no runner. See
[docs/EXEC_RUNNERS.md](../EXEC_RUNNERS.md#the-builtin-runners).

## Downloading Cloud Storage objects

`heph.gcp.gcs_object(...)` declares the download of one object. For a private
one, `heph.gcp.gcs_auth(...)` presents the credential whose token is sent.

Private downloads need a heph release that has
[`heph.http_fetch.bearer`](../CREDENTIALS.md#hephhttp_fetchbearer): upgrade an
older heph.

<!-- tested: which url and targets it declares, crates/plugin-gcp/src/gcs_object_tests.rs; the fetch, crates/e2e/tests/e2e/gcs_object.rs -->
```python
# //auth/BUILD
target(
    name = "gcs",
    driver = "auth.credential",
    sources = [
        # Laptop: the gcloud login. CI: what google-github-actions/auth set up.
        heph.gcp.access_token(tools = "//tools:gcloud"),
    ],
    present = heph.gcp.gcs_auth(),
)

# //third_party/BUILD
heph.gcp.gcs_object(
    name = "protoc",
    uri = "gs://acme-tools/protoc/29.3/protoc-linux-x86_64.tar.gz",
    sha256 = "<sha256>",
    credentials = ["//auth:gcs"],
    extract = True,
    strip_components = 1,
)
```

A credential has one presentation, so downloads need a credential target of
their own. `heph.gcp.token_env` is for gcloud and the client libraries, and
heph's own download uses neither. Both targets can share one source list, so
you sign in once. [The `gcloud` tool targets](#the-gcloud-tool-targets)
declares `//tools:gcloud`.

The identity needs `storage.objects.get` on the object, with or without
`generation`. The role `roles/storage.objectViewer` has it.

### `heph.gcp.gcs_object`

It returns the main target's address. It declares an `http_fetch` and, with
`extract = True`, an `archive.extract`. The arguments of its own:

| Argument | Default | Meaning |
|---|---|---|
| `uri` | required | `gs://bucket/object`. Write the name as GCS lists it, and do not percent-encode it. A `#` is part of the name and does not start a generation. |
| `generation` | none | One generation of the object: the number `gcloud storage ls -a` prints after the `#`. |
| `endpoint` | none | Another address of the store: a regional endpoint (`https://storage.europe-west3.rep.googleapis.com`), a private one or an emulator. It may hold a port and a path. `https://storage.cloud.google.com` is refused, because it serves browsers only. Give `gcs_auth` the same one. |
| `unpinned` | `False` | Says that the content cannot be pinned, which silences the warning about a missing `sha256` ([what that asserts](../CREDENTIALS.md#every-fetch)). |

`name`, `sha256`, `extract`, `format`, `strip_components`, `include`,
`support_files`, `executable`, `max_bytes`, `max_entries`, `out`,
`credentials` and `cache` are the ones `heph.gh.release_asset` takes, described in
[GH_RELEASES.md](../GH_RELEASES.md) and by `heph inspect functions`. The file's
own name is the last segment of the object's name. `credentials` takes one
credential. Without it the request is anonymous, and heph uses no identity of
the machine.

**Pin a private object with `sha256`.** `generation` alone does not pin. It
selects the bytes, but only `sha256` checks them. Without `sha256`, the bytes
that one identity gets are cached for every identity. If you do not know the
hash, leave `sha256` out on the first run. The warning then prints it.

**A pinned private object is stored in the remote cache**, for everyone who can
read that cache. `cache = {"remote": False}` keeps it on the machine.

### `heph.gcp.gcs_auth`

`heph.gcp.gcs_auth(endpoint = None)` is a presentation: put it in `present`. It
is short for `heph.http_fetch.bearer(["storage.googleapis.com"])`, and works
for a plain `http_fetch` of a GCS URL too. With `endpoint` it covers that
server's host and port instead. The token goes over `https` only, except to a
loopback host. A URL anywhere else fails. It is never fetched without the
credential.

`endpoint` here only says where the token may go, so it is in no cache key. The
object's URL is in the key.

### Limits

- **An object stored with `Content-Encoding: gzip` lands compressed**, as it is
  stored. `sha256` is the checksum of those bytes.
- **An object with a `?` in its name** cannot be declared, because a `?` in
  `uri` is refused as the start of a query.
- **OIDC tokens as a source.** GCS takes an access token, and heph does not
  exchange an OIDC token for one. In CI, use `google-github-actions/auth`, as
  above.
- **HMAC keys, signed URLs, requester-pays buckets and customer-supplied
  encryption keys** are not supported.

### Troubleshooting GCS downloads

| What you see | What to do |
|---|---|
| `HTTP 403 AccessDenied`, and ``the target names no `credentials` `` | The object is private: add `credentials`. GCS can also refuse a name that does not exist when the caller may not list the bucket, so check `uri` too. |
| `HTTP 403 AccessDenied` with a credential | The identity [may not read the object](#downloading-cloud-storage-objects), or it does not exist. `heph auth explain //auth:gcs` shows which source won. |
| ``credential //auth:gcs via exec(gcloud from //tools:gcloud): `gcloud` exited with code …`` | gcloud printed no token, and its own message follows. If the login expired, sign in again: `heph auth login //auth:gcs`. In CI, rerun the login step. |
| `HTTP 401` with a credential | The server does not accept the token. Sign in again: `heph auth login //auth:gcs`. In CI, rerun the login step. |
| `HTTP 404` | No such object or generation. For `gs://b/tool#17`, write `uri = "gs://b/tool", generation = 17`. |
| `the credential covers storage.googleapis.com, not …` | The object has an `endpoint`: give `gcs_auth` the same one. |
| ``no credential in `credentials` can authenticate GET to …`` | The credential is presented for gcloud. Declare a second one with the same `sources` and `present = heph.gcp.gcs_auth()`. If it is presented with `heph.gcp.workload_identity`, see the next row. |
| ``the credential did not answer with HTTP headers. A credential made for another tool cannot authenticate a fetch …`` | The credential is presented with the `gcp` helper. That helper and `heph.gcp.workload_identity` present an OIDC token, which GCS does not take. Declare a credential whose source yields an access token, as [above](#downloading-cloud-storage-objects). |

## Remote cache

The plugin serves `gs://` caches on Google Cloud Storage:

```yaml
# .hephconfig
caches:
  shared:
    uri: gs://acme-heph-cache/main     # bucket, then the prefix the cache writes under
    credential: //auth:cache           # a cache that writes needs one (below)
```

**No `endpoint` or `region`.** The backend takes no cache option. It refuses
either one, and does not ignore it.

**`https://storage.googleapis.com/…` stays a plain HTTP cache.** The plugin
claims no `https://` host. `heph tool plugin list` lists none under its backend,
and `--json` has an empty `cache_backends[].https_hosts`. So heph can read a
public bucket over plain HTTP, unsigned.

Write a bucket that needs signing as `gs://`. Over `https://`, with or without the
plugin, nothing refuses it at the start. Its requests go out unsigned, and the
bucket answers 403 at the first lookup. heph then turns the cache off for the run
with an `authentication failed` warning. The warning says that the cache has no
`credential:` and names the plugin's scheme.
<!-- tested: crates/e2e/tests/e2e/cache_backend_plugin.rs::the_gcs_host_behind_https_stays_an_http_cache -->

### Who signs: nobody, without a credential

A cache's `credential:` is the only thing that signs its requests. The
backend reads no identity of its own. It ignores:

- Application Default Credentials (`GOOGLE_APPLICATION_CREDENTIALS`, gcloud's
  `~/.config/gcloud/application_default_credentials.json`);
- the metadata server on Google Cloud;
- `GOOGLE_SERVICE_ACCOUNT`, `GOOGLE_SERVICE_ACCOUNT_KEY` and
  `GOOGLE_BEARER_TOKEN`.
<!-- tested: crates/plugin-gcp/src/backend/tests.rs::an_uncredentialed_cache_sends_unsigned_requests_ignoring_ambient_credentials -->

A cache with no `credential:` sends its requests unsigned. It can still read a
public bucket: give that cache `write: false`. A cache writes by default. heph
refuses one that writes with no `credential:` when the command starts, before any
target runs:

```
remote cache `shared` has `write: true` but no `credential:`, so its uploads would go out unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig, or set `write: false` on the cache to only read from it
```
<!-- tested: crates/bin-e2e/tests/cache_backend.rs::each_cloud_plugin_serves_its_scheme_to_a_strict_command -->

A private bucket refuses the first lookup of a read-only cache. heph then turns
the cache off for the rest of the run:

```
remote cache "shared": authentication failed (…); builds continue without it for the rest of this run. The cache has no `credential:`, so its requests are unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig
```
<!-- tested: crates/plugin-gcp/src/backend/tests.rs::a_private_bucket_refusing_an_unsigned_cache_is_an_auth_failure -->
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_plugin_refusal_names_credential_and_the_kinds -->

Give the cache a credential, as in the next section.

### Where the store is: the environment

The backend reads where the bucket is and how to reach it from heph's
environment. It uses one namespace only, the most specific one that sets
anything:

1. `HEPH_CACHE_SHARED_*`: this cache only. The name is the cache's key in upper
   case, with `_` for each character that a shell variable cannot hold.
2. `HEPH_GCS_*`: every `gs://` cache.
3. `GOOGLE_*`, the usual Google variables.

The suffix is the setting's name with or without its `GOOGLE_` prefix, as in
`HEPH_GCS_BASE_URL` and `GOOGLE_PROXY_URL`. The backend reads these settings:

- `BASE_URL` (another endpoint, such as an emulator);
- `BUCKET` (or `BUCKET_NAME`);
- `SKIP_SIGNATURE`;
- object_store's HTTP client options (`PROXY_URL`, `TIMEOUT`, `CONNECT_TIMEOUT`,
  `ALLOW_HTTP` and similar ones).

heph refuses a name under `HEPH_GCS_` that is not a setting. It does not ignore
it.
<!-- tested: crates/plugin-gcp/src/backend/tests.rs::gcs_scoped_env_configures_the_store -->

In heph's namespaces, some settings would choose who signs:
`HEPH_GCS_SERVICE_ACCOUNT`, `HEPH_GCS_SERVICE_ACCOUNT_KEY`,
`HEPH_GCS_APPLICATION_CREDENTIALS`, `HEPH_GCS_BEARER_TOKEN`, or the same under
`HEPH_CACHE_<NAME>_`. On a cache with no `credential:`, heph refuses such a
setting. Someone set it for heph on purpose, and heph does not read it. The cache
is off from its first use, with a warning that names the variable:

```
remote cache "shared": authentication failed (open the cache backend `gcs` of plugin "gcp": `HEPH_GCS_SERVICE_ACCOUNT_KEY` would choose who signs this cache's requests, and heph does not read it: only the credential the cache names (`credential:`) signs them. Unset it); builds continue without it for the rest of this run. The cache has no `credential:`, so its requests are unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig
```
<!-- tested: crates/plugin-gcp/src/backend/tests.rs::a_heph_signing_setting_without_a_credential_is_refused -->

On a cache with a `credential:`, heph ignores such a setting.

### Who signs: a credential

With `credential:`, the cache signs with that credential's `bearer` token
(`token`, an OAuth access token for Cloud Storage). It reads no identity from
the environment. The backend asks heph for the token on each request. So after
heph renews a token, the next request carries the new one.

```yaml
# .hephconfig
caches:
  shared:
    uri: gs://acme-heph-cache/main
    credential: //auth:cache
```

`heph.gcp.access_token` yields exactly that. On GitHub Actions, heph presents
`//auth:gcp` to the same gcloud (see the
[first recipe](#one-credential-gcloud-auth-login-on-a-laptop-workload-identity-on-github-actions)).
gcloud then runs as the federated identity, because `heph.gcp.workload_identity`
sets `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`:

```python
# //auth/BUILD
target(
    name    = "cache",
    driver  = "auth.credential",
    sources = [
        # GitHub Actions: gcloud runs as //auth:gcp's federated identity.
        heph.gcp.access_token(tools = "//tools:gcloud", credentials = ["//auth:gcp"],
                              when = "env:GITHUB_ACTIONS"),
        # Laptop: the developer's own `gcloud auth login`.
        heph.gcp.access_token(tools = "//tools:gcloud"),
    ],
    present = heph.gcp.token_env(),
)
```

`present` is there for a target that names the credential. The cache reads
the material, not the presentation.

The identity needs `roles/storage.objectUser` on the bucket, or
`roles/storage.objectViewer` for a cache with `write: false`. heph builds
`//tools:gcloud` locally, and never reads it from the cache that this credential
gives access to.

The CI source names a credential of its own. So when its token expires, heph
cannot run it again under a target's lock. The cache skips that one operation,
and the next target that misses locally fetches the token again (see
[Remote caches](../CREDENTIALS.md#remote-caches)). heph runs the laptop source
again in place.

### Migrating from ambient credentials

In older versions, a `gs://` cache signed with the machine's own login:
Application Default Credentials, gcloud, or the metadata server. Such a cache now
sends its requests unsigned.

To keep the login each machine already has, name a credential that asks gcloud for
it, in the configuration that your shell's variables select:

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

```yaml
# .hephconfig
caches:
  shared:
    uri: gs://acme-heph-cache/main
    credential: //auth:cache
```

`//@heph/bin:gcloud`, heph's target for a host binary, runs the `gcloud` on
heph's `PATH`.

- **On a laptop**, the source reads the login of `gcloud auth login`.
  `CLOUDSDK_CONFIG`, `CLOUDSDK_ACTIVE_CONFIG_NAME` and `CLOUDSDK_CORE_ACCOUNT`
  select its configuration and account when they are set. `access_token` passes
  them by default (its `pass_env`). Their values key the stored token, so when you
  change the configuration, heph fetches a new token.
- **On GitHub Actions**, `google-github-actions/auth` is the only step needed. It
  sets `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE` to the credentials file it writes.
  The source passes that variable by default, and gcloud reads the file in place
  of a login.

[Migrating a cloud cache from ambient credentials](../CREDENTIALS.md#migrating-a-cloud-cache-from-ambient-credentials)
covers a laptop with only an ADC login and a self-hosted runner on Google Cloud. It
also says what the command sees, and how to read the warning when it still fails.

## Troubleshooting

- `heph auth status` says which credentials apply here.
  `heph auth explain //auth:gcp` prints the whole chain: each source, why heph
  skipped it, and which one won. Under each source it compares what the source
  yields with what its presentation accepts. `heph tool plugin list` shows whether
  `gcp` (and `gh`, for the CI source) loaded.
- The plugin is not configured: `heph.gcp.access_token: no plugin named "gcp"; …`
  and
  ``A plugin's functions exist once the workspace configures it: add its entry to `plugins:` in `.hephconfig` ``.
  Add the `plugins:` entry from [Setup](#setup).
- `credential //auth:gcp needs a sign-in (exec(gcloud from //tools:gcloud))`:
  the gcloud login expired. Run `heph auth login //auth:gcp`.
- `` credential //auth:gcp: source 2 (exec(gcloud from //tools:gcloud)) yields bearer (fields: token), but `…` needs `id_token` … ``:
  the credential pairs an access token with `heph.gcp.workload_identity` or the
  `gcp` helper, which present a subject token for federation. Present
  `heph.gcp.access_token` with `heph.gcp.token_env()`. heph refuses the reverse in
  the same way: an OIDC token presented with `token_env`, which needs `token`.
  <!-- tested: crates/e2e/tests/e2e/credential_kinds.rs::vendor_kind_matching -->
- `` the gcp credential helper needs an `audience` — the workload-identity pool provider this token is presented for ``:
  a `{"helper": {"presenter": "gcp"}}` with no `audience`. Give the
  provider's `//iam.googleapis.com/projects/…` name. heph also refuses a
  `${read://…}` in `audience`, because it writes the document before the run.
  <!-- tested: crates/plugin-gcp/src/tests.rs::the_check_needs_an_audience -->
- `` heph.gcp.access_token: `tools` must not be empty `` (or `bin`): give the
  argument a value. heph also refuses an unknown argument, and the error names it.
  `access_token` takes `tools`, `bin`, `ttl`, `login`, `env`, `config_helper`,
  `pass_env`, `when`, `credentials`, `present` and `hint`.
  <!-- tested: crates/plugin-gcp/src/functions/tests.rs::bad_arguments_are_refused_naming_the_function -->
- On a laptop, a token expires during the run in Terraform, which was given
  `GOOGLE_OAUTH_ACCESS_TOKEN`: the credential is presented with
  `token_env(adc = False)`, and heph never renews that variable. gcloud and
  `gke-gcloud-auth-plugin` read the refreshed file instead. For Terraform,
  remove `adc = False` unless the target runs in a container. The default
  leaves the variable empty, so Terraform renews through ADC.
- A client library runs as the developer's own login (or, on CI, finds no
  credentials) under `token_env(adc = False)`: the libraries ignore
  `GOOGLE_OAUTH_ACCESS_TOKEN` and use ADC's own search. Remove
  `adc = False`.
- A library asks for a project: no credential carries one. Set
  `GOOGLE_CLOUD_PROJECT` (or `CLOUDSDK_CORE_PROJECT` for gcloud) in the
  target's `env`.
- `unsupported credential type external_account_authorized_user` (or a similar
  error) from a client: the library is older than the document (Go
  `golang.org/x/oauth2` before v0.13.0). Upgrade it, or present with
  `token_env(adc = False)`.
- A client says it found no credentials
  (`could not find default credentials`, `DefaultCredentialsError`) under
  `token_env()`. Check, in order:
  1. Does `echo $GOOGLE_APPLICATION_CREDENTIALS` inside the target print a value?
     If not, the credential is presented with `adc = False`, or not through
     `token_env` at all. `heph auth explain //auth:gcp` shows which. heph does not
     support a client that only knows the GCE metadata server, not ADC's file.
  2. Does the target run under a runner?
     - A runner can say that its process cannot reach the listener, as for a
       container with a network of its own. heph then refuses the run before it
       starts. The error names the credential, the address, the runner's reason
       and `adc = False`. Present the credential with `token_env(adc = False)`.
     - heph cannot see that a runner enters a container through `wrap` or
       `session`, so it lets the run start. The client then finds nothing at the
       address.
  3. What did the listener answer?
     `HEPH_LOG=info,engine::engine::credential_listener=debug` on heph logs each
     request it answered (credential, method, path, status).
     - No request: the client never reached the listener.
     - A `403` that names a `Host`: the client used another name for the address.
     - A `404`: the client asked for another path than `/token`.
     - A `401` on `/token`: the `refresh_token` is not this run's. The document
       was copied from another run.
  4. Does the tool read `~/.config/gcloud/application_default_credentials.json`
     itself, not through ADC? It then gets the developer's own login, not the
     credential heph acquired. `gcloud auth application-default revoke`
     removes that file.
  <!-- tested: crates/engine/src/engine/credential_listener_tests.rs::listener_refuses_a_request_naming_another_host -->
- `GOOGLE_APPLICATION_CREDENTIALS` presented `but this target already sets it`
  under `token_env()`: the target's `env`, `pass_env` or `runtime_pass_env` names
  another ADC file, which would win over heph's. Remove it.
  - The same holds for `GOOGLE_OAUTH_ACCESS_TOKEN`, `GOOGLE_CREDENTIALS`,
    `GOOGLE_CLOUD_KEYFILE_JSON` and `GCLOUD_KEYFILE_JSON`, which Terraform reads
    before ADC.
  - An example is a shell that exports `$(gcloud auth print-access-token)`, with a
    target that has `runtime_pass_env = ["*"]`.
  <!-- tested: crates/e2e/tests/e2e/credential_vendor_functions.rs::gcp_adc_refuses_an_inherited_terraform_token -->
  <!-- tested: crates/e2e/tests/e2e/credential_vendor_functions.rs::gcp_adc_refuses_a_target_setting_the_adc_variable -->
- `heph could not get the access token: …` in a 503 from the token endpoint:
  the token expired and its source failed to refresh it. The rest of the
  message is that failure, for example a gcloud login to renew with
  `heph auth login`.
  <!-- tested: crates/plugin-gcp/src/adc_tests.rs::a_failed_refresh_is_a_503_naming_the_reason -->
- On Actions without `id-token: write`, the OIDC source does not apply. Its hint
  is ``add `permissions: { id-token: write }` to the job``. The chain goes on to
  the laptop source, which then fails when it runs `gcloud config config-helper`,
  because a runner has no gcloud login. `heph auth explain` shows that heph
  skipped the OIDC source.
- Errors from Google's STS (`invalid_grant`,
  `The audience in ID Token … does not match the expected audience`) come from the
  SDK, not heph. Either the `actions_id_token` audience does not match the
  provider's allowed audiences, or the attribute condition rejected the
  repository. `cat "$GOOGLE_APPLICATION_CREDENTIALS"` inside the target shows the
  document the SDK read.
- gcloud keeps a config directory (`CLOUDSDK_CONFIG`, `~/.config/gcloud` by
  default) and writes logs there. Nobody has checked whether it needs a writable
  one inside a sandbox. If it fails to write there, point `CLOUDSDK_CONFIG` at a
  writable directory in the run. The token file and the credential override win
  over any account in that directory.
- A `gs://` cache without the plugin:
  `` remote cache `shared` uses the scheme `gs://`, which no configured plugin provides: add the plugin that provides `gs://` to `plugins:` in `.hephconfig` … ``.
  Add the `plugins:` entry from [Setup](#setup).
  <!-- tested: crates/bin-e2e/tests/cache_backend.rs::each_cloud_plugin_serves_its_scheme_to_a_strict_command -->
- `` remote cache `shared` has `write: true` but no `credential:`, so its uploads would go out unsigned: … ``:
  a cache that writes must name a credential. Give it one, as in
  [Who signs: a credential](#who-signs-a-credential), or `write: false` to
  only read from a public bucket.
  <!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_writing_plugin_cache_is_refused_at_startup -->
- `` remote cache "shared": authentication failed (…); … The cache has no `credential:`, so its requests are unsigned: … ``:
  the bucket is private and the cache names no credential, so its requests
  are unsigned.
  - None of these signs a cache: a gcloud login, Application Default Credentials,
    `GOOGLE_APPLICATION_CREDENTIALS` and the metadata server. This includes the
    `external_account` file that `google-github-actions/auth` writes.
  - Give the cache a credential, as in
    [Who signs: a credential](#who-signs-a-credential). An `oidc` source alone
    yields an identity token, not the access token the cache needs. Use
    `heph.gcp.access_token` with the federated identity presented to it, as there.
  <!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_plugin_refusal_names_credential_and_the_kinds -->
- `` `HEPH_GCS_BEARER_TOKEN` would choose who signs this cache's requests, and heph does not read it: only the credential the cache names (`credential:`) signs them. Unset it ``
  (or another signing setting under `HEPH_GCS_` or `HEPH_CACHE_<NAME>_`):
  unset the variable, and give the cache a credential if the bucket is
  private. See [Where the store is](#where-the-store-is-the-environment).
  <!-- tested: crates/plugin-gcp/src/backend/tests.rs::a_heph_signing_setting_without_a_credential_is_refused -->
- `` `endpoint` is not a setting of the backend that serves gs://…: it takes none `` (or `` `region` ``):
  drop the option.
  <!-- tested: crates/plugin-gcp/src/backend/tests.rs::endpoint_or_region_on_gs_is_rejected -->
- `` unknown remote cache setting `HEPH_GCS_…`: `HEPH_GCS_` is heph's own namespace, and `…` is not a setting this store understands; remove it, or see the store's documentation for its settings ``:
  a misspelt variable.
  <!-- tested: crates/plugin-gcp/src/backend/tests.rs::an_unknown_scoped_setting_is_rejected_by_name -->
