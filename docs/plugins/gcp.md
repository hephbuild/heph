# The `gcp` plugin

The `gcp` plugin carries everything heph knows about Google Cloud credentials:
the `gcp` presenter (the executable credential source of an `external_account`
file), and the BUILD functions `heph.gcp.access_token` (gcloud's own login as a
source), `heph.gcp.token_env` and `heph.gcp.workload_identity` (presentations).
The credential model those build on, the chain, the generic sources and the
presentation shapes, is in [docs/CREDENTIALS.md](../CREDENTIALS.md).

## Setup

The plugin ships as its own cdylib, `heph-gcp-plugin`. A workspace that calls
`heph.gcp.*`, or presents through a `helper` naming `"gcp"`, adds its manifest
to `plugins:` in `.hephconfig`:

```yaml
plugins:
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/heph-gcp-plugin.json
    checksum: sha256:…   # pins the manifest; the manifest pins the cdylib
```

It is not built into heph. `<version>` is a heph release, and the
`checksum` is the content of the `heph-gcp-plugin.json.sha256` asset that
release publishes beside the manifest. A local build is named with `path:` to
its manifest instead of `url:`.

`heph tool plugin list` lists it once it loads, with its functions
(`heph.gcp.access_token`, …), and `heph inspect functions` prints each one's
documentation. The CI recipes below also call `heph.gh.actions_id_token`, which
needs the [`gh` plugin](gh.md#setup) in `plugins:` too.

Without it, a BUILD file calling `heph.gcp.*` is refused at evaluation, and a
consumer of a credential presenting through `gcp` is refused before anything
is acquired (see [What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins)).

`gcloud` is never taken from the host: `heph.gcp.access_token` takes `tools`, the
tool targets you declare (`//tools:gcloud` below; one address or a list), and
`bin`, the CLI's file name in them. A GKE deploy also carries
`gke-gcloud-auth-plugin` and `kubectl` as tools (see the [`k8s` page](k8s.md#gke-and-eks-use-no-function)).

### The `gcloud` tool targets

The builtin `nix` driver gives the same pinned SDK on all three platforms (it
needs `nix` on the host). nixpkgs ships the SDK without its optional
components; `withExtraComponents` adds `gke-gcloud-auth-plugin` to it:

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

One target per program: a `nix` target with several `programs` has one output
group per program, and a consumer would have to name each as
`//tools:gcloud|gcloud`. Both SDK targets build the same nix expression, so
the plugin runs inside the SDK it shipped with.

Other ways:

- **The CLI already on heph's `PATH`** (a devenv shell, Homebrew):
  `tools = "//@heph/bin:gcloud"`, heph's host-binary target. Nothing is pinned:
  each machine runs the version it has.
- **A download.** Google ships the SDK as a per-platform tarball
  (`google-cloud-cli-<version>-<os>-<arch>.tar.gz`) whose components are
  installed with `gcloud components install`, so a download needs an install
  step. `nix` avoids that.

## What the target sees

| Presentation | Environment | Files (`0600`, gone with the sandbox) |
|---|---|---|
| `heph.gcp.token_env()` (`adc = True`, the default) | `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`; `GOOGLE_APPLICATION_CREDENTIALS`, naming the authorized-user document; `GOOGLE_OAUTH_ACCESS_TOKEN`, `GOOGLE_CREDENTIALS`, `GOOGLE_CLOUD_KEYFILE_JSON` and `GCLOUD_KEYFILE_JSON`, empty | `access-token`, the bare access token, rewritten ahead of expiry; `gcp-adc-endpoint.json`, the document, whose `token_url` is `http://127.0.0.1:<port>/token` of the token endpoint heph serves for the run |
| `heph.gcp.token_env(adc = False)` | `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`, `GOOGLE_OAUTH_ACCESS_TOKEN` | `access-token`, as above |
| `heph.gcp.workload_identity(audience, impersonate)` | `GOOGLE_APPLICATION_CREDENTIALS`, `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`, both naming the document | `token`, the OIDC subject token; `adc`, an `external_account` document whose `credential_source.file` is `token` |
| `{"helper": {"presenter": "gcp", "audience": …, "impersonate": …}}` | the same two, plus `GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES=1` | `gcp-adc.json`, an `external_account` document whose `credential_source.executable` runs `heph __auth-helper gcp`, so the SDK asks for a fresh subject token whenever it needs one |

The two `external_account` forms differ only in where the subject token comes
from. The file form holds the token the run started with and is rewritten
ahead of its expiry, like any presented file; the helper form calls back. Both
exchange the token at `https://sts.googleapis.com/v1/token` themselves (heph
performs no exchange), and with `impersonate` both name
`https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/<impersonate>:generateAccessToken`.

The project, region and zone are not credentials: `CLOUDSDK_CORE_PROJECT`,
`CLOUDSDK_COMPUTE_REGION`, `CLOUDSDK_COMPUTE_ZONE`, `GOOGLE_CLOUD_PROJECT` and
`GCLOUD_PROJECT` select content, and nothing about a credential reaches a
cache key, so a presentation must not set them (a presenter that declares one
is refused when it loads). Set them in the consumer's `env`, where they are
hashed, or pass `--project`.

A process has one application default credential, so a target holds at most
one credential presenting it (`workload_identity`, the `gcp` helper, or
`token_env()` without `adc = False`): two are refused when the target is
parsed, naming both.
<!-- tested: crates/e2e/tests/e2e/credential_claims.rs::two_gcp_credentials_on_one_target_are_refused_naming_both -->

## Credentials

### `heph.gcp.access_token`

**`heph.gcp.access_token(tools, bin = "gcloud", ttl = None, login = None,
env = None, config_helper = True, pass_env = ["CLOUDSDK_ACTIVE_CONFIG_NAME",
"CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE", "CLOUDSDK_CONFIG",
"CLOUDSDK_CORE_ACCOUNT"])`**: gcloud's own
login as a bearer token. It reads `gcloud config config-helper --format=json
--min-expiry=15m` rather than `gcloud auth print-access-token`, which prints a
cached token with no expiry. gcloud hands back a cached token, so a fixed age
would overstate its life. config-helper reports the real end
(`credential.token_expiry`, the key kubectl's old gcp auth provider read), and
the ttl applies only when that is missing: when gcloud was itself given a bare
token (`auth/access_token_file`, `CLOUDSDK_AUTH_ACCESS_TOKEN`), whose age
neither gcloud nor heph knows, so the `ttl` is counted from heph's fetch.

`--min-expiry=15m` (gcloud 205.0.0 or later) makes gcloud refresh a cached
token with less than 15 minutes left. By default it refreshes only inside the
last 5 minutes, while heph refreshes a token up to 6.5 minutes before its end:
without the flag a refresh got the same token back, and a token fetched with 5
minutes left lapsed while its target waited for a sandbox or cpu, failing the
run with `credential //auth:gcp expired while //app:x waited to start`. With
it every token heph fetches has 15 minutes or more left, and gcloud still
refreshes once per hour-long token. With `tools = "//tools:gcloud"`:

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

`tools` is the exec's `tools` as given: one address or a list, in order.
The `gcloud` the command runs must be a file one of them provides, and so
must each login argv[0].

`config-helper` is a hidden gcloud command: gcloud does not document it, and
does not promise to keep it. If a gcloud release drops or changes it, the
source fails (heph never switches commands on its own). **`config_helper =
False`** declares the documented `gcloud auth print-access-token` instead:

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

`print-access-token` prints the bare token and no expiry, so heph takes it to
live `ttl`, **5 minutes** from its fetch unless `ttl` says otherwise. The
guess is deliberately short: `print-access-token` hands back gcloud's cached
token, of any age, and gcloud refreshes it only in its last 5 minutes, so 5
minutes is the one life every token it returns is sure to have. Overstating
it would present a token the server already refuses; the cost of
understating it is a `gcloud` call about every 2.5 minutes (the refresh
ahead) while a run lasts. The flag is part of the declaration, so switching
it re-acquires the credential once.
<!-- tested: crates/e2e/tests/e2e/credential_vendor_functions.rs::gcp_access_token_without_config_helper_reads_print_access_token -->

Three optional arguments go straight to that exec, for a sign-in that is not
`gcloud auth login` into the user's own `~/.config/gcloud`. `login` and `env`
are written only when they are set, so a call without them expands, and
keys, as above.

- **`login`** replaces the default login. It takes what `heph.auth.exec`'s
  `login` takes: one argv, or a list of argvs that `heph auth login` runs in
  order. `login = []` declares none.
- **`env`** sets variables for the command and its `login`, as
  `heph.auth.exec`'s `env` does. `${workspace}` in a value is the workspace
  root. `PATH` is refused.
- **`pass_env`** hands host variables to the command by name, as
  `heph.auth.exec`'s `pass_env` does. The default is the four that choose
  which gcloud configuration, account and credentials the command reads:
  `CLOUDSDK_CONFIG` (the configuration directory),
  `CLOUDSDK_ACTIVE_CONFIG_NAME` (a named configuration in it),
  `CLOUDSDK_CORE_ACCOUNT` (one of its accounts) and
  `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE` (a credentials file gcloud reads
  in place of a login; `google-github-actions/auth` sets it). So the login
  your shell selects is the one heph reads, and their values key the stored
  token: a token fetched under one configuration is never served under
  another.
  `CLOUDSDK_CORE_PROJECT` is left out (a token belongs to an account, not a
  project), and so is every variable that holds or names a token. A list
  replaces the default, and `pass_env = []` passes none. `env` wins a name
  both set.
  <!-- tested: crates/e2e/tests/credential.rs::{gcp_access_token_passes_the_hosts_gcloud_config_by_default, gcp_access_token_passes_the_hosts_credential_file_override_by_default, gcp_access_token_with_an_empty_pass_env_passes_nothing} -->

gcloud keeps its logins and its active account in its configuration
directory. `CLOUDSDK_CONFIG` moves that directory, so a workspace can keep
its own sign-in apart from the user's other gcloud work, and
`CLOUDSDK_CORE_ACCOUNT` picks one of its accounts:

```python
heph.gcp.access_token(
    tools = "//tools:gcloud",
    env   = {"CLOUDSDK_CONFIG": "${workspace}/.gcloud",  # gitignored
             "CLOUDSDK_CORE_ACCOUNT": "deployer@acme.com"},
)
```

`heph auth login` then runs `gcloud auth login` with the same variables, so
the login lands in `.gcloud` and the command reads it from there.

A workforce identity federation login (the user signs in through the
company's identity provider, not a Google account) passes the pool's login
configuration, and `--no-browser` prints a command to finish the sign-in on
a machine with a browser, for a remote shell:

```python
heph.gcp.access_token(
    tools = "//tools:gcloud",
    login = [["gcloud", "auth", "login", "--no-browser",
              "--login-config=/etc/gcloud/workforce-login.json"]],
)
```

`gcloud iam workforce-pools create-login-config` writes that file. Its path
must be one every machine has: a login argv's arguments are written as
given, and only `env` values substitute `${workspace}`.

### `heph.gcp.token_env`

**`heph.gcp.token_env(adc = True)`** is a presentation, not a source: put it
in `present`. It hands an OAuth access token (kind `bearer`, what
`heph.gcp.access_token` yields) to gcloud, to Terraform and to every Google
client library. `adc = True` is the default, so `token_env()` is this
presentation:

```python
{
    "files":  {"access-token": "${token}"},
    "env":    {"CLOUDSDK_AUTH_ACCESS_TOKEN_FILE": "${file:access-token}"},
    "helper": {"presenter": "gcp.adc"},
}
```

- `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` is gcloud's `auth/access_token_file`
  property (every property `<section>/<name>` is also
  `CLOUDSDK_<SECTION>_<NAME>`): gcloud uses the token in that file and
  ignores the active account. So `gcloud` itself, and every tool that asks
  gcloud for its token (`gke-gcloud-auth-plugin` by default, see
  [GKE and EKS use no function](k8s.md#gke-and-eks-use-no-function)), runs as
  the credential. The file is written when the target starts, from material
  at least the skew margin (`min(60s, lifetime/2)`) from its end, then
  rewritten ahead of expiry (see
  [Refresh ahead](../CREDENTIALS.md#refresh-ahead-files-rewritten-before-they-expire)),
  so a `gcloud` command started late in a long run reads a live token.
- The `gcp.adc` helper hands the token to Application Default Credentials
  through a token endpoint heph serves for the run's length (see
  [Laptop: Application Default Credentials](#laptop-application-default-credentials)):
  `GOOGLE_APPLICATION_CREDENTIALS` names a document whose refresh goes to it.
  It comes first in ADC's search, ahead of the developer's own
  `application_default_credentials.json`, and a token that lapses mid-run is
  refreshed when the library asks.

It reads `${token}` and nothing else, so a source that yields an `id_token`
or an `aws` key pair is refused by kind (I14).

ADC is the default because the Google client libraries ignore
`GOOGLE_OAUTH_ACCESS_TOKEN`. Under a presentation that sets only that
variable, a library in the target falls to ADC's own search and silently runs
as the developer's `application_default_credentials.json`, not as the
credential.

**`GOOGLE_OAUTH_ACCESS_TOKEN` is presented empty.** It is the Terraform (and
OpenTofu) google provider's `access_token`, which the provider prefers over
ADC, and it is a snapshot that never renews: with it set, a laptop apply would
still die when its token expires, although heph's token endpoint could have
renewed it. Without it, the provider falls back to ADC, finds heph's document,
and renews mid-apply. The provider reads three more variables before ADC, each a
credential document: `GOOGLE_CREDENTIALS`, `GOOGLE_CLOUD_KEYFILE_JSON` and
`GCLOUD_KEYFILE_JSON`. The helper presents all four empty, which the provider
takes as unset, so a value the target would inherit through its `env`,
`pass_env`, `runtime_pass_env` or a producer's `transitive` env clashes with
the presented one and is refused, rather than silently outranking heph.
`GOOGLE_IMPERSONATE_SERVICE_ACCOUNT` is not presented: impersonating another
service account on top of the identity heph presents is the target's own
choice, set in its `env`. Code in the target that read
`GOOGLE_OAUTH_ACCESS_TOKEN` directly sees an empty value: have it read the
file `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` names, which stays fresh, or use ADC.

`CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` stays. gcloud prefers it over anything ADC
finds, but it is a file heph rewrites ahead of expiry and gcloud re-reads, so
it renews; and no client library or Terraform reads it.

Written by hand, the helper is `{"presenter": "gcp.adc"}` and takes no
setting; any other key is refused when the credential is parsed.
<!-- tested: crates/e2e/tests/e2e/credential_vendor_functions.rs::gcp_adc_hand_written_helper_serves_the_token -->

**`heph.gcp.token_env(adc = False)`** serves nothing. It is the template
alone, the token file and the variable:

```python
{
    "files": {"access-token": "${token}"},
    "env":   {"CLOUDSDK_AUTH_ACCESS_TOKEN_FILE": "${file:access-token}",
              "GOOGLE_OAUTH_ACCESS_TOKEN":       "${token}"},
}
```

Pass it when the consumer cannot use the token endpoint:

- **It runs in a container.** A container with a network of its own has its
  own `127.0.0.1` and cannot reach the endpoint on the host's. Host
  networking on a daemon that runs on this host (`--network=host` on Linux)
  shares the host's loopback; nothing else does. heph refuses a run whose
  runner says it cannot reach the listener (the `oci` container runner,
  unless both hold; not devenv's), and names `adc = False`.
- **Its client library predates `external_account_authorized_user`**
  (2023): Go's `golang.org/x/oauth2` before v0.13.0 refuses the document.
  The [table](#laptop-application-default-credentials) has the versions.

What it gives up: the variable is a snapshot, handed over once. The Terraform
google provider reads it when it starts and says it cannot renew these
tokens. A gcloud token lives an hour and `config-helper` can hand back one
minted up to 45 minutes ago, so a Terraform apply can get anywhere from 15
minutes to an hour, and one that runs past it fails with an expired token. A
client library ignores the variable and falls to the developer's own ADC
(unset on CI). The file renews as above. `token_env(adc = False)` is byte for
byte what `token_env()` was before ADC became its default, so its resolution
key is that one's; the default's moved once, and a credential that presented
it is acquired again on its next run.

An API that bills a quota project to a user token may answer 403 where the
developer's own ADC file, which often carries `quota_project_id`, worked. The
document carries none: the billing project is the target's choice, not the
credential's. Set `GOOGLE_CLOUD_QUOTA_PROJECT` in the target's `env`.

### `heph.gcp.workload_identity`

**`heph.gcp.workload_identity(audience, impersonate = None)`** is a
presentation: it presents an OIDC token as Google workload identity
federation, a `0600` token file plus the `external_account` document
Application Default Credentials consumers read, pointed at by both
`GOOGLE_APPLICATION_CREDENTIALS` and `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`
(so gcloud's own login and ADC are one credential). `audience` is the full
pool-provider audience (`//iam.googleapis.com/projects/…`); pass `impersonate`
when the service does not accept a federated identity directly.

The `gcp` presentations carry a *subject token* for workload identity
federation, so their source must yield `id_token` (the CI source,
`heph.gh.actions_id_token`, does). `heph.gcp.access_token` yields `bearer`,
and a credential that pairs it with a `gcp` presentation is refused by kind.

`heph inspect functions` prints each function's full documentation.

### The `gcp` presenter

| Presenter | How it is presented | Wire shape |
|---|---|---|
| `gcp` | an `external_account` file whose `credential_source.executable` names the helper, plus `GOOGLE_EXTERNAL_ACCOUNT_ALLOW_EXECUTABLES=1` | JSON on stdout: `version`, `success`, `token_type`, the token, `expiration_time` |
| `gcp.adc` | `GOOGLE_APPLICATION_CREDENTIALS`, naming `gcp-adc-endpoint.json`, an `external_account_authorized_user` document whose `token_url` is `/token` on a listener heph opens on `127.0.0.1` for the run, and whose `refresh_token` is the run's secret; Terraform's four credential variables, empty | `POST /token` answers a refresh carrying the run's secret: `access_token`, `expires_in`, `token_type: Bearer`. Every other path is a 404 |

The `gcp` variable is not optional decoration — no Google SDK will run an
executable credential source without it, and forgetting it by hand produces an
error from inside the SDK rather than from heph.

### GKE

GKE needs no function: its kubeconfig already names `gke-gcloud-auth-plugin`.
The laptop and CI chain for a GKE deploy, and what the plugin needs from the
sandbox, are under
[GKE and EKS use no function](k8s.md#gke-and-eks-use-no-function) on the `k8s`
page.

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

The two `audience`s are different strings on purpose. The one on
`actions_id_token` is the `aud` GitHub writes into the token; a pool provider
created without `--allowed-audiences` accepts only its own resource name with
`https:`. The one on `workload_identity` is what the SDK sends to Google's STS,
the provider's resource name with `//`. `impersonate` names the service
account the SDK exchanges the federated token for: most Google APIs accept a
federated principal directly, but Cloud Run, kubectl from inside GKE and HCP
Terraform need a service account.

The sources present differently. That is allowed (the CI half writes an
`external_account` document, the laptop half an access token), and a
consumer must read the credential the way both present it. gcloud,
Terraform's google provider and a Google client library read both halves:
`heph.gcp.token_env()` defaults to `adc = True`, so the laptop half is
Application Default Credentials too, a `GOOGLE_APPLICATION_CREDENTIALS`
document refreshed from a token endpoint heph serves for the run (see
[`heph.gcp.token_env`](#hephgcptoken_env) and
[Client libraries](#client-libraries-application-default-credentials)).

Signing in on a laptop:

```sh
heph auth status                 # one row per credential; non-zero unless all are ok
heph auth login //auth:gcp       # runs `gcloud auth login` from //tools:gcloud
```

`heph.gcp.access_token` reads gcloud's user login (`gcloud auth login`), not
Application Default Credentials (`gcloud auth application-default login`).
A build never signs in: with the login expired it fails with
`credential //auth:gcp needs a sign-in (exec(gcloud from //tools:gcloud))` and
the hint ``run `heph auth login //auth:gcp` ``.

On Google's side, once per project (real `gcloud` commands; `acme` is the
GitHub organization):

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

The pool lives in a project number (`123456789012`), not a project ID. On
Actions, the job needs the token permission; nothing else is installed, since
heph is what fetches the OIDC token and writes the document
(`google-github-actions/auth` is not needed):

```yaml
permissions:
  id-token: write    # heph.gh.actions_id_token
  contents: read
steps:
  - uses: actions/checkout@v4
  - run: heph run //deploy:upload
```

**A deploy that outlives the token.** On Actions, the OIDC token in the
`token` file is rewritten ahead of its expiry, and Google's SDKs re-read the
file when they exchange again. To have the SDK ask for a fresh token itself,
present the CI source through the `gcp` helper instead:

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

gcloud runs as the credential on both halves: on a laptop through
`CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`, which it re-reads, so a long `gcloud`
command started late in the run gets a live token; on Actions through
`CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`. On a laptop, Terraform's google
provider finds `GOOGLE_OAUTH_ACCESS_TOKEN` empty, so it falls back to
Application Default Credentials, reaches heph's token endpoint and renews
mid-apply. Under `token_env(adc = False)` it reads that variable instead,
once, when it starts, and an apply that outlives that token fails with an
expired token (see [`heph.gcp.token_env`](#hephgcptoken_env)). On Actions it reads the
`external_account` document through `GOOGLE_APPLICATION_CREDENTIALS` and
renews on its own. `//tools:terraform` is declared like the gcloud tool
(`pkgs.terraform`, or `pkgs.opentofu` with `programs = ["tofu"]`).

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
is a tool of the deploy too: gcloud reads the presented token file on a laptop
and the presented `external_account` on Actions. With
`--internal-ip` or `--dns-endpoint`, `get-credentials` writes the private or
DNS endpoint instead. [The `k8s` page](k8s.md) covers kubeconfigs further,
including a laptop deploy that must outlast the token.

### Client libraries: Application Default Credentials

Google's client libraries (Go `cloud.google.com/go/...`, Python
`google-cloud-*`, the Java and Node libraries) find their credential through
Application Default Credentials, which reads `GOOGLE_APPLICATION_CREDENTIALS`.
On Actions, `heph.gcp.workload_identity` points it at the `external_account`
document, and the library performs the exchange (and the impersonation)
itself; nothing in the code changes:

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

No ADC file type holds a bare access token, so on a laptop a presentation of
one (`token_env(adc = False)`) sets nothing ADC reads. ADC (every Google client library,
Terraform's google provider, `gke-gcloud-auth-plugin
--use_application_default_credentials`) takes the first credential it finds,
in this order:

1. the file `GOOGLE_APPLICATION_CREDENTIALS` names;
2. the well-known file, `~/.config/gcloud/application_default_credentials.json`,
   which `gcloud auth application-default login` writes. Leaving `HOME`
   unset does not hide it: Go falls back to the passwd entry's home
   (`user.Current()`), and Python's `expanduser` and Java's `user.home` do
   the same;
3. the GCE metadata server.

Passing `~/.config/gcloud` through with `heph.auth.passthrough` would hand
the developer's refresh token to every target, and with no presentation in
the first place the library silently runs as the developer's own login.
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

For the run's length heph serves a token endpoint on `127.0.0.1`, on a port
the kernel picks, and presents `GOOGLE_APPLICATION_CREDENTIALS`, naming a
`0600` `external_account_authorized_user` document:
`{"type": "external_account_authorized_user", "client_id": "heph",
"client_secret": "heph-listener", "refresh_token": "<secret>", "token_url":
"http://127.0.0.1:<port>/token"}`. A library refreshes it by POSTing
`grant_type=refresh_token&refresh_token=<secret>` to the endpoint, which
answers the access token and its remaining life. The `<secret>` is minted for
this run's listener; a request without it gets a 401, judged before heph
fetches the token, so it makes the run refresh nothing. The endpoint answers
`POST /token` and nothing else: every other path is a 404. A client that only
knows the GCE metadata server (`GCE_METADATA_HOST`) is not supported.

**Why heph is first.** The document is source 1 of ADC's order, so a
developer's own `application_default_credentials.json` (source 2) is never
read, and the run is the credential the chain declared, on every laptop
alike, whether or not its owner once ran `gcloud auth application-default
login`. A `GOOGLE_APPLICATION_CREDENTIALS` the target's `env`, `pass_env`,
`runtime_pass_env` or a producer's `transitive` env would set clashes with
the presented one and is refused, naming the variable, instead of silently
winning. One in a runner's declared environment is overridden: the target's
presented variables are laid over it, so heph's wins. What heph cannot see is
a runner whose own program sets the variable again after heph hands over the
environment: a `wrap` runner over `nix develop` or `devenv shell` whose shell
defines it, or a container whose entrypoint exports it. Such a runner is
fingerprinted, so every machine runs the same way, but as the runner's
identity, not the declared one; keep `GOOGLE_APPLICATION_CREDENTIALS` out of
it.

Each token request is answered from the credential's current material. When
the token has lapsed, heph re-runs the source first, as the helper socket
does, so a long test or apply renews. No refresh token or other long-lived
secret reaches the target. gcloud itself keeps reading the token file.

Every library reads that document and accepts a plain-http loopback
`token_url`; none validates it (read from each library's source):

| Library | Since | Fields it requires | Refresh request | Response read |
|---|---|---|---|---|
| Go `golang.org/x/oauth2/google` | v0.13.0 (Terraform's provider pins v0.38.0) | `client_id`, `client_secret`, `refresh_token`, `token_url`, all non-empty | `POST` form `grant_type=refresh_token&refresh_token=…`, client id and secret as HTTP Basic | `access_token`, `expires_in` (a missing one expires at once), optional `refresh_token` |
| Go `cloud.google.com/go/auth` | (Terraform's provider pins v0.24.1) | the same four | the same | the same |
| Python `google-auth` | | the same four, to refresh | the same, Basic auth when `client_id` is set | `access_token`, `expires_in` (required), optional `refresh_token` |
| Java `google-auth-library` | | the same four, non-blank | the same | `access_token` and `expires_in` required, optional `refresh_token` |
| Node `google-auth-library` | | none checked up front | the same, Basic auth when both are present | `access_token`, `expires_in`, optional `refresh_token` |

None requires `universe_domain` (it defaults to `googleapis.com`) or sends a
`scope`: the token answered is used as it is. Leave
`GOOGLE_AUTH_TRUST_BOUNDARY_ENABLED` unset, or Python looks up a trust
boundary the document has no audience for.

The project id is not answered: it selects which project's data a tool
reads, so it is content, never part of a credential (see
[the contract](../CREDENTIALS.md#the-contract)). Set the project in the
target's own `env`: `GOOGLE_CLOUD_PROJECT` for the client libraries and
Terraform, `CLOUDSDK_CORE_PROJECT` for gcloud. A library that needs a project
and finds none says so.

**Who can read the token while the run lasts.** The token endpoint answers
only a request carrying the secret, and the secret is only in the presented
document, a `0600` file. A local process that cannot read that file cannot
get the token from the endpoint. What can read it: the target, and anything
it runs or hands the document to; and, since the file is the user's, another
process of the same user. The helper socket checks the caller's uid; a TCP
port cannot, so the secret is the whole check. It is checked before heph
fetches the token: a request without the secret never starts a refresh of
the credential, and is answered at once. Any local process can still
hold the listener's 32 connections to deny the run its token. The host
refuses a request whose `Host` is not `127.0.0.1:<port>`, so a web page that
rebinds its own name to 127.0.0.1 is refused too. The port is closed when
the run ends, is cancelled or times out.

**Containers.** A target in a container with a network of its own cannot
reach the host's `127.0.0.1`, so the listener does not work there, as a
helper presentation does not. Before the command starts, heph asks the
target's runner whether its process reaches the listener, and **refuses the
run** when it says no, naming the credential, the address, the runner and
its reason, then the remedy: present a container's credential with
`token_env(adc = False)`, which serves nothing (see
[`heph.gcp.token_env`](#hephgcptoken_env)). An `oci.runner` reaches it only
when its `run_args` give the container the host's network
(`run_args = ["--network=host"]`) and its Docker daemon runs on this host,
rootful: a Linux host's own daemon, not Docker Desktop's (its host network
is its VM's), nor a rootless one. devenv's runner, and a target with no
runner, reach it. See [docs/EXEC_RUNNERS.md](../EXEC_RUNNERS.md#the-builtin-runners).

## Remote cache

The plugin serves `gs://` caches on Google Cloud Storage:

```yaml
# .hephconfig
caches:
  shared:
    uri: gs://acme-heph-cache/main     # bucket, then the prefix the cache writes under
    credential: //auth:cache           # a cache that writes needs one (below)
```

**No `endpoint` or `region`.** The backend takes no cache option, and refuses
either rather than ignoring it.

**`https://storage.googleapis.com/…` stays a plain HTTP cache.** The plugin
claims no `https://` host (`heph tool plugin list` lists none under its backend,
and `--json` has an empty `cache_backends[].https_hosts`): a public bucket
read over plain HTTP, unsigned,
worked before the backend moved into the plugin and still does. A bucket that
needs signing is written `gs://`. Over `https://`, with or without the plugin,
nothing refuses it up front: its requests go out unsigned, the bucket answers
403 at the first lookup, and the cache is turned off for the run with an
`authentication failed` warning that says the cache has no `credential:` and
points at the plugin's scheme.
<!-- tested: crates/e2e/tests/e2e/cache_backend_plugin.rs::the_gcs_host_behind_https_stays_an_http_cache -->

### Who signs: nobody, without a credential

A cache's `credential:` is the only thing that signs its requests. The
backend reads no identity of its own: not Application Default Credentials
(`GOOGLE_APPLICATION_CREDENTIALS`, gcloud's
`~/.config/gcloud/application_default_credentials.json`), not the metadata
server on Google Cloud, and not `GOOGLE_SERVICE_ACCOUNT`,
`GOOGLE_SERVICE_ACCOUNT_KEY` or `GOOGLE_BEARER_TOKEN`. Such a variable in the
environment is ignored.
<!-- tested: crates/plugin-gcp/src/backend/tests.rs::an_uncredentialed_cache_sends_unsigned_requests_ignoring_ambient_credentials -->

A cache with no `credential:` sends its requests unsigned. A public bucket
still reads; give that cache `write: false`. One that writes (the default)
with no `credential:` is refused when the command starts, before any target
runs:

```
remote cache `shared` has `write: true` but no `credential:`, so its uploads would go out unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig, or set `write: false` on the cache to only read from it
```
<!-- tested: crates/bin-e2e/tests/cache_backend.rs::each_cloud_plugin_serves_its_scheme_to_a_strict_command -->

A private bucket refuses a read-only cache's first lookup, and the cache is
off for the rest of the run:

```
remote cache "shared": authentication failed (…); builds continue without it for the rest of this run. The cache has no `credential:`, so its requests are unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig
```
<!-- tested: crates/plugin-gcp/src/backend/tests.rs::a_private_bucket_refusing_an_unsigned_cache_is_an_auth_failure -->
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_plugin_refusal_names_credential_and_the_kinds -->

Give the cache a credential, as in the next section.

### Where the store is: the environment

The backend reads where the bucket is and how to reach it from heph's
environment, the most specific namespace that sets anything taking the store
alone:

1. `HEPH_CACHE_SHARED_*`: this cache only (the cache's key upper-cased, with
   anything a shell cannot spell as `_`);
2. `HEPH_GCS_*`: every `gs://` cache;
3. the ambient `GOOGLE_*`.

The suffix is the setting's name with or without its `GOOGLE_` half. The
settings it reads are `BASE_URL` (another endpoint, such as an emulator),
`BUCKET` (or `BUCKET_NAME`), `SKIP_SIGNATURE`, and object_store's HTTP client
options (`PROXY_URL`, `TIMEOUT`, `CONNECT_TIMEOUT`, `ALLOW_HTTP` and the
like): `HEPH_GCS_BASE_URL`, `GOOGLE_PROXY_URL`. A name under `HEPH_GCS_`
that is no setting is refused, not ignored.
<!-- tested: crates/plugin-gcp/src/backend/tests.rs::gcs_scoped_env_configures_the_store -->

A setting that would choose who signs is refused in heph's namespaces on a
cache with no `credential:`: `HEPH_GCS_SERVICE_ACCOUNT`,
`HEPH_GCS_SERVICE_ACCOUNT_KEY`, `HEPH_GCS_APPLICATION_CREDENTIALS`,
`HEPH_GCS_BEARER_TOKEN`, or the same under `HEPH_CACHE_<NAME>_`. It was set
for heph on purpose, and heph does not read it. The cache is off from its
first use, with a warning naming the variable:

```
remote cache "shared": authentication failed (open the cache backend `gcs` of plugin "gcp": `HEPH_GCS_SERVICE_ACCOUNT_KEY` would choose who signs this cache's requests, and heph does not read it: only the credential the cache names (`credential:`) signs them. Unset it); builds continue without it for the rest of this run. The cache has no `credential:`, so its requests are unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig
```
<!-- tested: crates/plugin-gcp/src/backend/tests.rs::a_heph_signing_setting_without_a_credential_is_refused -->

On a cache with a `credential:`, such a setting is ignored.

### Who signs: a credential

With `credential:`, the cache signs with that credential's `bearer` token
(`token`, an OAuth access token for Cloud Storage) and reads no identity from
the environment. The token is asked of heph on each request, so one heph
renewed is the one the next request carries.

```yaml
# .hephconfig
caches:
  shared:
    uri: gs://acme-heph-cache/main
    credential: //auth:cache
```

`heph.gcp.access_token` yields exactly that. On GitHub Actions, the same
gcloud runs as the federated identity when `//auth:gcp` (the
[first recipe](#one-credential-gcloud-auth-login-on-a-laptop-workload-identity-on-github-actions))
is presented to it, since `heph.gcp.workload_identity` sets
`CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`:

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

`present` is there for a target that names the credential; the cache reads
the material, not the presentation. The identity needs
`roles/storage.objectUser` on the bucket (`roles/storage.objectViewer` for a
cache with `write: false`). `//tools:gcloud` is built locally, never read from
the cache this credential unlocks.

The CI source names a credential of its own, so when its token lapses it
cannot be re-run under a target's lock: the cache sits out that one
operation, and the next target that misses locally fetches it again (see
[Remote caches](../CREDENTIALS.md#remote-caches)). The laptop source is
re-run in place.

### Migrating from ambient credentials

A `gs://` cache that signed with the machine's own login (Application
Default Credentials, gcloud, the metadata server) now goes out unsigned. To
keep signing with the login each machine already has, name a credential
that asks gcloud for it, in the configuration your shell's variables select:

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

`//@heph/bin:gcloud`, heph's host-binary target, runs the `gcloud` on heph's
`PATH`. On a laptop the source reads `gcloud auth login`, in the
configuration and account `CLOUDSDK_CONFIG`, `CLOUDSDK_ACTIVE_CONFIG_NAME`
and `CLOUDSDK_CORE_ACCOUNT` select when they are set: `access_token` passes
them by default (its `pass_env`). Their values key the stored token, so
switching configuration fetches a fresh one. On GitHub
Actions, `google-github-actions/auth` is the only step needed. It sets
`CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE` to the credentials file it writes,
the source passes that variable by default, and gcloud reads the file in
place of a login. A laptop
with only an ADC login, a self-hosted runner on Google Cloud, what the
command sees and how to read the warning when it still fails are in
[Migrating a cloud cache from ambient credentials](../CREDENTIALS.md#migrating-a-cloud-cache-from-ambient-credentials).

## Troubleshooting

- `heph auth status` says which credentials apply here; `heph auth explain
  //auth:gcp` prints the whole chain: each source, why it was skipped, which
  won, and under each source what it yields against what its presentation
  accepts. `heph tool plugin list` shows whether `gcp` (and `gh`, for the CI
  half) loaded.
- The plugin is not configured: `heph.gcp.access_token: no plugin named
  "gcp"; …` and ``A plugin's functions exist once the workspace configures
  it: add its entry to `plugins:` in `.hephconfig` ``. Add the `plugins:`
  entry from [Setup](#setup).
- `credential //auth:gcp needs a sign-in (exec(gcloud from //tools:gcloud))`:
  the gcloud login expired. Run `heph auth login //auth:gcp`.
- `` credential //auth:gcp: source 2 (exec(gcloud from //tools:gcloud)) yields bearer (fields: token), but `…` needs `id_token` … ``:
  an access token paired with `heph.gcp.workload_identity` or the `gcp`
  helper, which present a subject token for federation. Present
  `heph.gcp.access_token` with `heph.gcp.token_env()`. The reverse, an OIDC
  token presented with `token_env`, is refused the same way, needing `token`.
  <!-- tested: crates/e2e/tests/e2e/credential_kinds.rs::vendor_kind_matching -->
- `` the gcp credential helper needs an `audience` — the workload-identity pool provider this token is presented for ``:
  a `{"helper": {"presenter": "gcp"}}` with no `audience`. Give the
  provider's `//iam.googleapis.com/projects/…` name. A `${read://…}` in
  `audience` is refused too: the document is written before the run.
  <!-- tested: crates/plugin-gcp/src/tests.rs::the_check_needs_an_audience -->
- `` heph.gcp.access_token: `tools` must not be empty `` (or `bin`), and an
  unknown argument named in the error: `access_token` takes `tools`, `bin`,
  `ttl`, `login`, `env`, `when`, `credentials`, `present` and `hint`.
  <!-- tested: crates/plugin-gcp/src/functions/tests.rs::bad_arguments_are_refused_naming_the_function -->
- An expired token mid-run on a laptop, from Terraform given
  `GOOGLE_OAUTH_ACCESS_TOKEN`: the credential is presented with
  `token_env(adc = False)`, whose variable is a snapshot. gcloud and
  `gke-gcloud-auth-plugin` read the refreshed file instead. For Terraform,
  drop `adc = False` unless the target runs in a container: the default
  leaves the variable empty, so it renews through ADC.
- A client library runs as the developer's own login (or, on CI, finds no
  credentials) under `token_env(adc = False)`: the libraries ignore
  `GOOGLE_OAUTH_ACCESS_TOKEN` and fall to ADC's own search. Drop
  `adc = False`.
- A library asking for a project: no credential carries one. Set
  `GOOGLE_CLOUD_PROJECT` (or `CLOUDSDK_CORE_PROJECT` for gcloud) in the
  target's `env`.
- `unsupported credential type external_account_authorized_user` (or the
  like) from a client: the library predates the document (Go
  `golang.org/x/oauth2` before v0.13.0). Upgrade it, or present with
  `token_env(adc = False)`.
- A client says it found no credentials (`could not find default
  credentials`, `DefaultCredentialsError`) under `token_env()`.
  Check, in order:
  1. Inside the target, `echo $GOOGLE_APPLICATION_CREDENTIALS`: set? If not,
     the credential was presented with `adc = False`, or not through
     `token_env` at all; `heph auth explain //auth:gcp`. A client that only
     knows the GCE metadata server, not ADC's file, is not supported.
  2. Does the target run under a runner? A run whose runner says its
     process cannot reach the listener (a container with a network of its
     own) is refused before it starts, naming the credential, the address,
     the runner's reason and `adc = False`: present its credential with
     `token_env(adc = False)`. A runner that enters a container through
     `wrap` or `session` is opaque to heph, which lets the run through; the
     client then finds nothing at the address.
  3. `HEPH_LOG=info,engine::engine::credential_listener=debug` on heph logs
     each request the listener answered
     (credential, method, path, status): none means the client never reached
     it. A `403` naming a `Host` means the client addressed it by another
     name; a `404`, that it asked another path than `/token`; a `401` on
     `/token`, a `refresh_token` that is not this run's (a document copied
     from another run).
  4. A tool that reads `~/.config/gcloud/application_default_credentials.json`
     itself, not through ADC, gets the developer's own login, not the
     credential heph acquired. `gcloud auth application-default revoke`
     removes that file.
  <!-- tested: crates/engine/src/engine/credential_listener_tests.rs::listener_refuses_a_request_naming_another_host -->
- `GOOGLE_APPLICATION_CREDENTIALS` presented `but this target already sets
  it` under `token_env()`: the target's `env`, `pass_env` or
  `runtime_pass_env` names another ADC file, which would outrank heph's. Drop
  it. The same for `GOOGLE_OAUTH_ACCESS_TOKEN`, `GOOGLE_CREDENTIALS`,
  `GOOGLE_CLOUD_KEYFILE_JSON` and `GCLOUD_KEYFILE_JSON`, which Terraform
  reads before ADC (a shell that exports `$(gcloud auth print-access-token)`
  and a target with `runtime_pass_env = ["*"]`, say).
  <!-- tested: crates/e2e/tests/e2e/credential_vendor_functions.rs::gcp_adc_refuses_an_inherited_terraform_token -->
  <!-- tested: crates/e2e/tests/e2e/credential_vendor_functions.rs::gcp_adc_refuses_a_target_setting_the_adc_variable -->
- `heph could not get the access token: …` in a 503 from the token endpoint:
  the token had lapsed and its source failed to refresh it. The rest of the
  message is that failure, for example a gcloud login to renew with `heph
  auth login`.
  <!-- tested: crates/plugin-gcp/src/adc_tests.rs::a_failed_refresh_is_a_503_naming_the_reason -->
- On Actions, a missing `id-token: write` leaves the OIDC source
  inapplicable (its hint is ``add `permissions: { id-token: write }` to the
  job``), so the chain falls to the laptop source, which then fails running
  `gcloud config config-helper` (no gcloud login on a runner). `heph auth
  explain` shows the OIDC source skipped.
- Errors from Google's STS (`invalid_grant`, `The audience in ID Token …
  does not match the expected audience`) come from the SDK, not heph: the
  `actions_id_token` audience does not match the provider's allowed
  audiences, or the attribute condition rejected the repository. `cat
  "$GOOGLE_APPLICATION_CREDENTIALS"` inside the target shows the document
  the SDK read.
- gcloud keeps a config directory (`CLOUDSDK_CONFIG`, `~/.config/gcloud` by
  default) and writes logs there. Whether it needs a writable one inside a
  sandbox has not been checked; if it fails writing there, point
  `CLOUDSDK_CONFIG` at a writable directory in the run. The token file and
  the credential override take precedence over whatever account that
  directory holds.
- A `gs://` cache without the plugin: `` remote cache `shared` uses the
  scheme `gs://`, which no configured plugin provides: add the plugin that
  provides `gs://` to `plugins:` in `.hephconfig` … ``. Add the `plugins:`
  entry from [Setup](#setup).
  <!-- tested: crates/bin-e2e/tests/cache_backend.rs::each_cloud_plugin_serves_its_scheme_to_a_strict_command -->
- `` remote cache `shared` has `write: true` but no `credential:`, so its uploads would go out unsigned: … ``:
  a cache that writes must name a credential. Give it one, as in
  [Who signs: a credential](#who-signs-a-credential), or `write: false` to
  only read from a public bucket.
  <!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_writing_plugin_cache_is_refused_at_startup -->
- `` remote cache "shared": authentication failed (…); … The cache has no `credential:`, so its requests are unsigned: … ``:
  the bucket is private and the cache names no credential, so its requests
  went out unsigned. A gcloud login, Application Default Credentials,
  `GOOGLE_APPLICATION_CREDENTIALS` (the `external_account` file
  `google-github-actions/auth` writes included) and the metadata server do
  not sign a cache. Give it a credential, as in
  [Who signs: a credential](#who-signs-a-credential). An `oidc` source alone
  yields an identity token, not the access token the cache needs:
  `heph.gcp.access_token` with the federated identity presented to it, as
  there, is the way.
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
