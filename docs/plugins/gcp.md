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

`heph tool plugins` lists it once it loads, with its functions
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
| `heph.gcp.token_env()` | `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`, `GOOGLE_OAUTH_ACCESS_TOKEN` | `access-token`, the bare access token, rewritten ahead of expiry |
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
one credential presenting it (`workload_identity` or the `gcp` helper): two
are refused when the target is parsed, naming both.
<!-- tested: crates/e2e/tests/e2e/credential_claims.rs::two_gcp_credentials_on_one_target_are_refused_naming_both -->

## Credentials

### `heph.gcp.access_token`

**`heph.gcp.access_token(tools, bin = "gcloud", ttl = None, login = None,
env = None, config_helper = True)`**: gcloud's own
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

Two optional arguments go straight to that exec, for a sign-in that is not
`gcloud auth login` into the user's own `~/.config/gcloud`. Each is written
only when it is set, so a call without them expands, and keys, as above.

- **`login`** replaces the default login. It takes what `heph.auth.exec`'s
  `login` takes: one argv, or a list of argvs that `heph auth login` runs in
  order. `login = []` declares none.
- **`env`** sets variables for the command and its `login`, as
  `heph.auth.exec`'s `env` does. `${workspace}` in a value is the workspace
  root. `PATH` is refused.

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
  gcloud for its token (`gke-gcloud-auth-plugin` by default, see
  [GKE and EKS use no function](k8s.md#gke-and-eks-use-no-function)), runs as
  the credential.
- `GOOGLE_OAUTH_ACCESS_TOKEN` is the Terraform (and OpenTofu) google
  provider's `access_token`, which it prefers to `credentials`. The Google
  client libraries' Application Default Credentials do not read it.

It reads `${token}` and nothing else, so a source that yields an `id_token`
or an `aws` key pair is refused by kind (I14).

**The variable is a snapshot; the file is not.** Both are written when the
target starts, from material at least the skew margin (`min(60s,
lifetime/2)`) from its end. The file is then rewritten ahead of expiry (see
[Refresh ahead](../CREDENTIALS.md#refresh-ahead-files-rewritten-before-they-expire)),
so a `gcloud` command started late in a long run reads a live token. The
variable is handed over once: the Terraform google provider reads it when it
starts and says it cannot renew these tokens. A gcloud token lives an hour and
`config-helper` can hand back one minted up to an hour ago, so a Terraform
apply can get anywhere from about a minute to an hour. One that runs past it
fails with an expired token. For that, use a presentation that calls back (see
[GKE and EKS use no function](k8s.md#gke-and-eks-use-no-function)), or the CI
path.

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

<!-- tested: the laptop half, crates/e2e/tests/e2e/credential_vendor_functions.rs::gcp_token_env_presents_the_token_file_and_the_variable; the kind pairing, crates/e2e/tests/e2e/credential_kinds.rs::vendor_kind_matching. The two-source chain against Google is untested. -->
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
`external_account` document, the laptop half an access token), but a
consumer must read the credential the way both present it: gcloud reads
either, Terraform's google provider reads either, and a Google client library
reads only the CI half (see [Client libraries](#client-libraries-application-default-credentials)).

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

<!-- tested (gcloud re-reading the refreshed token file mid-run, and the variable staying a snapshot): crates/e2e/tests/e2e/credential_refresh_ahead.rs::token_env_file_is_refreshed_ahead_during_a_long_run -->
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
`CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`. Terraform's google provider reads
`GOOGLE_OAUTH_ACCESS_TOKEN` on a laptop, once, when it starts: an apply that
outlives that token fails with an expired token (see
[`heph.gcp.token_env`](#hephgcptoken_env)). On Actions it reads the
`external_account` document through `GOOGLE_APPLICATION_CREDENTIALS` and
renews on its own. `//tools:terraform` is declared like the gcloud tool
(`pkgs.terraform`, or `pkgs.opentofu` with `programs = ["tofu"]`).

### GKE with kubectl

`gcloud container clusters get-credentials` writes a kubeconfig, at the path
in `KUBECONFIG`, whose user runs `gke-gcloud-auth-plugin`. It holds the
cluster's endpoint and CA but no secret, so it is an ordinary output (see
[GKE and EKS use no function](k8s.md#gke-and-eks-use-no-function)):

<!-- tested (the laptop half: gke-gcloud-auth-plugin asking gcloud, which reads the presented token file): crates/bin-e2e/tests/credential_vendor.rs::gke_option_b_with_access_token_and_token_env -->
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

On a laptop, `heph.gcp.token_env()` sets nothing ADC reads: ADC does not
read `GOOGLE_OAUTH_ACCESS_TOKEN`, and the developer's
`~/.config/gcloud/application_default_credentials.json` is not the
credential heph acquired. Code that runs on a laptop takes the token
explicitly when `GOOGLE_APPLICATION_CREDENTIALS` is unset, for example in Go
`option.WithTokenSource(oauth2.StaticTokenSource(&oauth2.Token{AccessToken:
os.Getenv("GOOGLE_OAUTH_ACCESS_TOKEN")}))`, or in Python
`google.oauth2.credentials.Credentials(token=os.environ["GOOGLE_OAUTH_ACCESS_TOKEN"])`.
Such a token does not renew.

## Remote cache

The plugin serves `gs://` caches on Google Cloud Storage:

```yaml
# .hephconfig
caches:
  shared:
    uri: gs://acme-heph-cache/main     # bucket, then the prefix the cache writes under
```

**No `endpoint` or `region`.** The backend takes no cache option, and refuses
either rather than ignoring it.

**`https://storage.googleapis.com/…` stays a plain HTTP cache.** The plugin
claims no `https://` host (`heph tool plugins` lists none under its backend,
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
still reads; give that cache `write: false`, since an unsigned upload is
refused like any other request. A private bucket refuses the first lookup,
and the cache is off for the rest of the run:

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
that asks gcloud for it:

```python
# //auth/BUILD
target(
    name    = "cache",
    driver  = "auth.credential",
    sources = [heph.gcp.access_token(tools = "//@heph/bin:gcloud")],
    present = heph.gcp.token_env(),
)
```

```yaml
# .hephconfig
caches:
  shared:
    uri: gs://acme-heph-cache/main
    credential: //auth:cache
```

`//@heph/bin:gcloud` is the `gcloud` on heph's `PATH`. On a laptop the
source reads `gcloud auth login`. On GitHub Actions, after
`google-github-actions/auth`, a step runs `gcloud auth login
--cred-file="$GOOGLE_APPLICATION_CREDENTIALS"`: the source does not see the
variables the action sets, only what gcloud keeps under `HOME`. A laptop
with only an ADC login, a self-hosted runner on Google Cloud, what the
command sees and how to read the warning when it still fails are in
[Migrating a cloud cache from ambient credentials](../CREDENTIALS.md#migrating-a-cloud-cache-from-ambient-credentials).

## Troubleshooting

- `heph auth status` says which credentials apply here; `heph auth explain
  //auth:gcp` prints the whole chain: each source, why it was skipped, which
  won, and under each source what it yields against what its presentation
  accepts. `heph tool plugins` shows whether `gcp` (and `gh`, for the CI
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
- An expired token mid-run on a laptop, from Terraform or a client library
  given `GOOGLE_OAUTH_ACCESS_TOKEN`: the variable is a snapshot. gcloud and
  `gke-gcloud-auth-plugin` read the refreshed file instead; for anything
  else, run it on the CI path or keep the run under the token's hour.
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
- `` unknown remote cache setting `HEPH_GCS_…`: `HEPH_GCS_` is heph's own namespace, and `…` is not a setting this store understands ``:
  a misspelt variable.
  <!-- tested: crates/plugin-gcp/src/backend/tests.rs::an_unknown_scoped_setting_is_rejected_by_name -->
