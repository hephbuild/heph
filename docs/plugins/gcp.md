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
  - url: https://…/heph-gcp-plugin.json   # or `path:` to a local manifest
```

Without it, a BUILD file calling `heph.gcp.*` is refused at evaluation, and a
consumer of a credential presenting through `gcp` is refused before anything
is acquired (see [What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins)).

`gcloud` is never taken from the host: `heph.gcp.access_token` takes `tools`, the
tool targets you declare (`//tools:gcloud` below; one address or a list), and
`bin`, the CLI's file name in them. A GKE deploy also carries
`gke-gcloud-auth-plugin` and `kubectl` as tools (see the [`k8s` page](k8s.md#gke-and-eks-use-no-function)).

<!-- TODO(D2): worked `//tools:gcloud` and `//tools:gke-gcloud-auth-plugin`
tool targets, and the laptop + CI chain in full. -->

## Credentials

### `heph.gcp.access_token`

**`heph.gcp.access_token(tools, bin = "gcloud", ttl = "45m", login = None,
env = None)`**: gcloud's own
login as a bearer token. It reads `gcloud config config-helper --format=json`
rather than `gcloud auth print-access-token`, which prints a cached token with
no expiry. gcloud hands back a cached token until shortly before it ends, so a
fixed age would overstate its life. config-helper reports the real end
(`credential.token_expiry`, the key kubectl's old gcp auth provider read), and
the ttl applies only when that is missing. With `tools = "//tools:gcloud"`:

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

`tools` is the exec's `tools` as given: one address or a list, in order.
The `gcloud` the command runs must be a file one of them provides, and so
must each login argv[0].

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

<!-- TODO(D2): `gcloud auth login` on a laptop vs workload identity on
GitHub Actions, one credential; GKE kubectl through `gcloud container clusters
get-credentials`; Terraform's google provider. Name the test beside each
snippet. -->

## Remote cache

<!-- TODO(cred/5): the `gs://` backend, its environment and credentials. -->

## Troubleshooting

<!-- TODO(D2): `heph auth explain`, `heph tool plugins`, and the common
errors verbatim (missing plugin entry, `bearer` paired with a `gcp`
presentation, an expired snapshot token). -->
