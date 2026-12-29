# The `azure` plugin

The `azure` plugin carries everything heph knows about Azure: the remote
cache backend for Azure Blob Storage and ADLS Gen2 (`az://`, `adl://`,
`azure://`, `abfs://`, `abfss://`), and the BUILD function
`heph.azure.workload`, which presents an OIDC token as an Azure federated
credential. It has no presenter of its own: `heph.azure.workload` is a
template that `auth`'s template presenter renders. The credential model it
builds on, the chain, the generic sources and the presentation shapes, is in
[docs/CREDENTIALS.md](../CREDENTIALS.md).

## Setup

The plugin ships as its own cdylib, `heph-azure-plugin`. A workspace that
calls `heph.azure.*`, or has an Azure cache in `caches:`, adds its manifest to
`plugins:` in `.hephconfig`:

```yaml
plugins:
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/heph-azure-plugin.json
    checksum: sha256:…   # pins the manifest; the manifest pins the cdylib
```

It is not built into heph. `<version>` is a heph release, and the
`checksum` is the content of the `heph-azure-plugin.json.sha256` asset that
release publishes beside the manifest. A local build is named with `path:` to
its manifest instead of `url:`.

`heph tool plugin list` lists it once it loads, with `heph.azure.workload` and the
cache schemes it serves (`--json`: `cache_backends[].schemes`), and `heph
inspect functions` prints the function's documentation.

Without it, a BUILD file calling `heph.azure.workload` is refused at
evaluation, and an `az://` cache stops every command that uses a remote cache
(see [Troubleshooting](#troubleshooting)).

### The `az` tool target

Nothing in the plugin runs the Azure CLI. A recipe below that does (a
credential's `exec` source, or a target logging in) names a tool target you
declare. The builtin `nix` driver gives the same pinned CLI on all three
platforms (it needs `nix` on the host):

```python
# //tools/BUILD
NIXPKGS = "github:NixOS/nixpkgs/<pinned commit>"

# One output, `az`: what `tools` names.
target(name = "az", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.azure-cli"], programs = ["az"])
```

Or, unpinned, the CLI already on heph's `PATH` (a devenv shell, Homebrew, a
GitHub-hosted runner, which ships `az`): `//@heph/bin:az`, heph's host-binary
target.

## What the target sees

| Presentation | Environment | Files (`0600`, gone with the sandbox) |
|---|---|---|
| `heph.azure.workload(client_id, tenant_id)` | `AZURE_FEDERATED_TOKEN_FILE` (the token file's path), `AZURE_CLIENT_ID`, `AZURE_TENANT_ID` | `token`: the source's `id_token` |

Those three variables are what Azure's `WorkloadIdentityCredential` reads, and
so `DefaultAzureCredential` in every Azure SDK (Go `azidentity`, Python
`azure-identity`, .NET, Java, JavaScript). The CLI reads none of them on its
own: a target runs `az login` with them (see
[Recipes](#github-actions-oidc-to-workload-identity-federation)).

## Credentials

### `heph.azure.workload`

**`heph.azure.workload(client_id, tenant_id)`** is a presentation, not a
source: put it in `present`. Both arguments are required, non-empty strings:
the application (client) ID of the app registration or user-assigned managed
identity the token is federated to, and its directory (tenant) ID. Written
out, it is a template:

```python
{
    "files": {"token": "${id_token}"},
    "env":   {"AZURE_FEDERATED_TOKEN_FILE": "${file:token}",
              "AZURE_CLIENT_ID":            "<client_id>",
              "AZURE_TENANT_ID":            "<tenant_id>"},
}
```

It reads `${id_token}` and nothing else, so its source must yield an OIDC
token: `heph.gh.actions_id_token(...)` on GitHub Actions, or
`heph.auth.oidc("generic")` where the CI leaves one in `HEPH_OIDC_TOKEN` or
`HEPH_OIDC_TOKEN_FILE`. heph does no token exchange: the SDK (or `az login`)
trades the token for an Azure access token. The SDKs re-read the file each
time they exchange again, and heph rewrites it ahead of its expiry (see
[Refresh ahead](../CREDENTIALS.md#refresh-ahead-files-rewritten-before-they-expire)),
so a long run keeps a live token.

Azure has no credential-process protocol, so there is no Azure helper
presenter and no laptop counterpart to this presentation: the CLI and the
SDKs read a developer's login from `~/.azure`, which a target does not see.

### An Azure access token as a source

The cache backend takes `bearer` material (`token`). The CLI prints one for
Blob Storage, and `exec` reads it with no Azure code in heph:

```python
heph.auth.exec(
    ["az", "account", "get-access-token", "--resource", "https://storage.azure.com/",
     "--query", "{token: accessToken, expires: to_string(expires_on)}", "--output", "json"],
    fields  = {"token": "token"},
    expires = "expires",
    kind    = "bearer",
    login   = [["az", "login"]],
    tools   = ["//tools:az"],
)
```

`to_string(expires_on)` matters: `expires_on` is a Unix timestamp, and
`expires` reads a JSON number as a duration but an all-digit string as a
timestamp. `expiresOn` is local time without a zone, which `expires` refuses.
`expires_on` needs Azure CLI 2.54 or later.

`az account get-access-token` prints its cached token, and renews it only once
fewer than 5 minutes are left (MSAL's threshold); no flag asks for more. So an
acquired token can have as little as 5 minutes left. A target whose start waits
longer than that for cpu or a sandbox slot sees the token lapse; heph then runs
the command again, which by then renews it. Expect an extra `az` call on a
busy build rather than a failure.

## Recipes

### GitHub Actions OIDC to workload identity federation

<!-- tested: the presentation, crates/e2e/tests/credential.rs::azure_workload_presents_token_file_and_ids. The exchange against Azure is untested. -->
```python
# //auth/BUILD
target(
    name    = "azure",
    driver  = "auth.credential",
    sources = [
        # GitHub Actions: the job's OIDC token, for Microsoft Entra ID's
        # token exchange.
        heph.gh.actions_id_token(
            audience = "api://AzureADTokenExchange",
            present  = heph.azure.workload(
                client_id = "00000000-0000-0000-0000-000000000001",
                tenant_id = "00000000-0000-0000-0000-000000000002",
            ),
        ),
    ],
)
```

The consumer, the CLI first. `az login` writes its session under
`AZURE_CONFIG_DIR` (`~/.azure` by default), so the run points it into the
sandbox:

```python
# //deploy/BUILD
target(
    name        = "upload",
    driver      = "bash",
    cache       = False,
    credentials = ["//auth:azure"],
    tools       = ["//tools:az"],
    deps        = {"site": "//site:dist"},
    run = [
        'export AZURE_CONFIG_DIR="$PWD/.azure"',
        'az login --service-principal --username "$AZURE_CLIENT_ID" --tenant "$AZURE_TENANT_ID" '
        + '--federated-token "$(cat "$AZURE_FEDERATED_TOKEN_FILE")" --output none',
        'az storage blob upload-batch --auth-mode login --account-name acmesite '
        + '--destination \'$web\' --source "$SRC_SITE" --overwrite',
    ],
)
```

`az login` exchanges the token once, when it runs. A program using an Azure
SDK needs no login step: `DefaultAzureCredential` finds the three variables
and exchanges the file's token itself, again whenever its access token
lapses (Go: `azidentity.NewDefaultAzureCredential(nil)`; Python:
`azure.identity.DefaultAzureCredential()`). Terraform's `azurerm` provider
reads its own names; map them in the run:
`export ARM_USE_OIDC=true ARM_OIDC_TOKEN_FILE_PATH="$AZURE_FEDERATED_TOKEN_FILE"
ARM_CLIENT_ID="$AZURE_CLIENT_ID" ARM_TENANT_ID="$AZURE_TENANT_ID"`.

On Azure's side, once (real `az` commands; `acme/app` is the repository, and
the subject names the branch whose jobs may sign in):

```sh
az ad app create --display-name heph-ci --query appId -o tsv      # the client_id
az ad sp create --id <client_id>
az ad app federated-credential create --id <client_id> --parameters '{
  "name": "github-main",
  "issuer": "https://token.actions.githubusercontent.com",
  "subject": "repo:acme/app:ref:refs/heads/main",
  "audiences": ["api://AzureADTokenExchange"]
}'
az role assignment create --assignee <client_id> --role "Storage Blob Data Contributor" \
  --scope /subscriptions/<sub>/resourceGroups/<rg>/providers/Microsoft.Storage/storageAccounts/acmesite
az account show --query tenantId -o tsv                            # the tenant_id
```

A pull request's token has the subject `repo:acme/app:pull_request`, and a
job with an `environment:` has `repo:acme/app:environment:<name>`; each needs
a federated credential of its own. On Actions, the job needs the token
permission and nothing else (`azure/login` is not needed: heph fetches the
token and writes the file):

```yaml
permissions:
  id-token: write    # heph.gh.actions_id_token
  contents: read
steps:
  - uses: actions/checkout@v4
  - run: heph run //deploy:upload
```

`heph.gh.*` needs the [`gh` plugin](gh.md#setup) in `plugins:` too.

## Remote cache

An Azure cache is an `az://` URI naming the container, the storage account and
a prefix in it:

```yaml
# .hephconfig
caches:
  shared:
    uri: az://heph-cache@acmecache.blob.core.windows.net/main
    credential: //auth:cache    # a cache that writes needs one (below)
```

`acmecache.dfs.core.windows.net` (ADLS Gen2) works the same. `az://<container>/<prefix>`
with no account is accepted too, the account then coming from
`AZURE_STORAGE_ACCOUNT_NAME` (or `HEPH_AZURE_ACCOUNT_NAME`, below). `adl://`,
`azure://`, `abfs://` and `abfss://` are the other spellings object_store
reads; `abfss://<filesystem>@<account>.dfs.core.windows.net/<path>` is
Hadoop's.

**No `endpoint` or `region`.** The backend takes no cache option, and refuses
either rather than ignoring it. An emulator or a sovereign cloud goes in the
environment instead (`HEPH_AZURE_ENDPOINT`, `HEPH_AZURE_USE_EMULATOR`).

**The `https://` hosts are claimed.** With the plugin configured, a cache
written over `https://` on Blob Storage, ADLS Gen2 or Microsoft Fabric is
refused when the engine starts, since a plain HTTP cache would reach it
unsigned, and the error gives the `az://` form:

| Written as | Write it as |
|---|---|
| `https://<account>.blob.core.windows.net/<container>/<path>` | `az://<container>@<account>.blob.core.windows.net/<path>` |
| `https://<account>.dfs.core.windows.net/<filesystem>/<path>` | `az://<filesystem>@<account>.dfs.core.windows.net/<path>` |
| `https://<workspace>.dfs.fabric.microsoft.com/<item>/<path>` (and `blob.fabric.microsoft.com`) | `az://<item>@<workspace>.dfs.fabric.microsoft.com/<path>` |

<!-- tested: crates/e2e/tests/e2e/cache_backend_plugin.rs::a_cloud_store_host_behind_https_is_refused_by_its_plugin -->

`heph tool plugin list` shows these suffixes under `azure`'s backend (`--json`:
`cache_backends[].https_hosts`).

Without the plugin, such a URI is a plain HTTP cache, as any `https://` one
is: nothing refuses it up front, its requests go out unsigned, and a
container that is not public answers 403 (or 401) at the first lookup. The
cache is then turned off for the run with an `authentication failed` warning
that says the cache has no `credential:` and points at the plugin's scheme.
Configure the plugin, or write the cache as `az://`.
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_https_refusal_hints_at_a_plugin_scheme -->

### Who signs: nobody, without a credential

A cache's `credential:` is the only thing that signs its requests. The
backend reads no identity of its own: not the `az` CLI's login, not an
account key, SAS, client secret or bearer token (`AZURE_STORAGE_ACCOUNT_KEY`,
`AZURE_STORAGE_SAS_KEY`, `AZURE_CLIENT_SECRET`, `AZURE_STORAGE_TOKEN`), not a
federated token file (`AZURE_FEDERATED_TOKEN_FILE`), and not a managed
identity. Such a variable in the environment is ignored.
<!-- tested: crates/plugin-azure/src/tests.rs::an_uncredentialed_cache_sends_unsigned_requests_ignoring_ambient_credentials -->

A cache with no `credential:` sends its requests unsigned. A container with
public read access still reads; give that cache `write: false`. One that
writes (the default) with no `credential:` is refused when the command
starts, before any target runs:

```
remote cache `shared` has `write: true` but no `credential:`, so its uploads would go out unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig, or set `write: false` on the cache to only read from it
```
<!-- tested: crates/bin-e2e/tests/cache_backend.rs::each_cloud_plugin_serves_its_scheme_to_a_strict_command -->

A private container refuses a read-only cache's first lookup, and the cache
is off for the rest of the run:

```
remote cache "shared": authentication failed (…); builds continue without it for the rest of this run. The cache has no `credential:`, so its requests are unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig
```
<!-- tested: crates/plugin-azure/src/tests.rs::a_private_container_refusing_an_unsigned_cache_is_an_auth_failure -->
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_plugin_refusal_names_credential_and_the_kinds -->

Give the cache a credential, as in the next section.

### Where the store is: the environment

The backend reads where the account and container are and how to reach them
from heph's environment, the most specific namespace that sets anything
taking the store alone: `HEPH_CACHE_SHARED_*` (this cache only), then
`HEPH_AZURE_*` (every Azure cache), then the ambient `AZURE_*`. The suffix
is one of object_store's names for the setting, the short ones without
`AZURE_STORAGE_`. The settings it reads are `ACCOUNT_NAME`, `ENDPOINT`,
`USE_EMULATOR`, `USE_FABRIC_ENDPOINT`, `CONTAINER_NAME`, `SKIP_SIGNATURE`,
`DISABLE_TAGGING`, `ENCRYPTION_KEY`, and object_store's HTTP client options
(`PROXY_URL`, `TIMEOUT` and the like): `HEPH_AZURE_ACCOUNT_NAME` is
`AZURE_STORAGE_ACCOUNT_NAME` (`HEPH_AZURE_AZURE_STORAGE_ACCOUNT_NAME` works
too; `HEPH_AZURE_STORAGE_ACCOUNT_NAME` does not). A name under `HEPH_AZURE_`
that is no setting is refused, not ignored.

A setting that would choose who signs is refused in heph's namespaces on a
cache with no `credential:`: `HEPH_AZURE_ACCOUNT_KEY`, `HEPH_AZURE_SAS_KEY`,
`HEPH_AZURE_CLIENT_ID`, `HEPH_AZURE_CLIENT_SECRET`, `HEPH_AZURE_TOKEN`,
`HEPH_AZURE_USE_AZURE_CLI`, or the same under `HEPH_CACHE_<NAME>_`. It was
set for heph on purpose, and heph does not read it. The cache is off from
its first use, with a warning naming the variable (`` `HEPH_AZURE_USE_AZURE_CLI`
would choose who signs this cache's requests, and heph does not read it:
only the credential the cache names (`credential:`) signs them. Unset it ``).
<!-- tested: crates/plugin-azure/src/tests.rs::a_heph_signing_setting_without_a_credential_is_refused -->
On a cache with a `credential:`, such a setting is ignored.
<!-- tested: crates/plugin-azure/src/tests.rs::a_credentialed_cache_signs_with_the_hosts_token -->

### Who signs: a credential

With `credential:`, the cache signs with that credential's bearer token and
reads no credential from the environment. The token is asked of heph on each
request, so one heph refreshed is the one the next request carries:

```yaml
# .hephconfig
caches:
  shared:
    uri: az://heph-cache@acmecache.blob.core.windows.net/main
    credential: //auth:cache
```

```python
# //auth/BUILD
STORAGE_TOKEN = ["az", "account", "get-access-token", "--resource", "https://storage.azure.com/",
                 "--query", "{token: accessToken, expires: to_string(expires_on)}",
                 "--output", "json"]

target(
    name    = "cache",
    driver  = "auth.credential",
    sources = [
        # GitHub Actions: log the runner's az in with the job's OIDC token
        # (//auth:azure presents it), then print a storage token.
        heph.auth.exec(
            ["bash", "-c", 'az login --service-principal --username "$AZURE_CLIENT_ID" '
                           + '--tenant "$AZURE_TENANT_ID" --allow-no-subscriptions '
                           + '--federated-token "$(cat "$AZURE_FEDERATED_TOKEN_FILE")" --output none '
                           + '&& exec "$@"', "--"] + STORAGE_TOKEN,
            fields      = {"token": "token"},
            expires     = "expires",
            kind        = "bearer",
            credentials = ["//auth:azure"],
            when        = "env:GITHUB_ACTIONS",
        ),
        # Laptop: the developer's own `az login`.
        heph.auth.exec(
            STORAGE_TOKEN,
            fields  = {"token": "token"},
            expires = "expires",
            kind    = "bearer",
            login   = [["az", "login"]],
            tools   = ["//tools:az"],
        ),
    ],
    present = {"env": {"AZURE_STORAGE_TOKEN": "${token}"}},
)
```

The CI source names no `tools`, so it runs the host's `bash` and the runner's
preinstalled `az`. `present` is there for a target that names the credential;
the cache reads the material, not the presentation. The identity needs a
data-plane role on the account, such as `Storage Blob Data Contributor`
(`Storage Blob Data Reader` for a read-only cache, with `write: false`).

The material lapses with the token (about an hour). The laptop source is
re-run in place when it does. The CI source names a credential of its own, so
it cannot be re-run under a target's lock: the cache sits out that one
operation and the next target that misses locally fetches it again (see
[Remote caches](../CREDENTIALS.md#remote-caches)).

### Migrating from ambient credentials

An Azure cache that signed with the machine's own identity (an `az login`,
a managed identity, an account key) now goes out unsigned. To keep signing
with the `az` login each machine already has, name a credential that asks
the host's `az` for a storage token:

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

```yaml
# .hephconfig
caches:
  shared:
    uri: az://heph-cache@acmecache.blob.core.windows.net/main
    credential: //auth:cache
```

The source has no `tools`, so it runs the `az` on heph's `PATH`, and reads
the login `az` keeps under `AZURE_CONFIG_DIR` when your shell sets it,
`~/.azure` otherwise; the value keys the stored token, so another config
directory fetches a fresh one. `azure/login` runs `az login` on the
runner, so the same source works on GitHub Actions with no other step. A
machine with a managed identity runs `az login --identity` once. An account
key or SAS has no replacement: the cache takes `bearer` material only. What the
command sees and how to read the warning when it still fails are in
[Migrating a cloud cache from ambient credentials](../CREDENTIALS.md#migrating-a-cloud-cache-from-ambient-credentials).

## Troubleshooting

- `heph tool plugin list` shows whether `azure` loaded and that it serves `az://`.
  `heph auth explain //auth:azure` prints the chain: each source, why it was
  skipped, which won, and what it yields against what the presentation reads.
- The plugin is not configured, for a cache:

  ```
  remote cache `shared` uses the scheme `az://`, which no configured plugin provides: add the plugin that provides `az://` to `plugins:` in `.hephconfig` (its environment variables are read by that plugin once it is configured), or remove the cache `shared` from `caches:` (`heph tool plugin list` lists what each configured plugin provides; see "Who serves a cache's scheme" in docs/CREDENTIALS.md)
  ```
  <!-- tested: crates/bin-e2e/tests/cache_backend.rs::each_cloud_plugin_serves_its_scheme_to_a_strict_command -->

  and for the function, `heph.azure.workload: no plugin named "azure"; …`.
  Add the `plugins:` entry from [Setup](#setup).
- `` `endpoint` is not a setting of the backend that serves az://…: it takes none ``
  (or `` `region` ``): drop the option; see [Remote cache](#remote-cache).
  <!-- tested: crates/plugin-azure/src/tests.rs::endpoint_or_region_on_an_azure_scheme_is_rejected -->
- `` unknown remote cache setting `HEPH_AZURE_ACOUNT_NAME`: `HEPH_AZURE_` is heph's own namespace, and `acount_name` is not a setting this store understands; remove it, or see the store's documentation for its settings ``:
  a misspelt variable. `HEPH_CACHE_<NAME>_…` is checked the same way.
  <!-- tested: crates/plugin-azure/src/tests.rs::an_unknown_scoped_setting_is_rejected_by_name -->
- `` remote cache uri https://acmecache.blob.core.windows.net/heph-cache/main is a cloud object store's own host over https://, which a plain HTTP cache would reach without signing: write it as `az://heph-cache@acmecache.blob.core.windows.net/main`, which the cache backend `azure` serves … ``:
  write the `uri` as it says.
- `` the cache credential has no bearer material: it yields access_key_id, secret_access_key; an Azure cache accepts bearer (`token`) ``:
  the cache's credential yields another kind. Give its source a field map
  naming `token` and `kind = "bearer"`, as above. It names the fields, never
  their values.
  <!-- tested: crates/plugin-azure/src/tests.rs::material_of_another_kind_is_refused_naming_its_fields -->
- `` heph.azure.workload: `client_id` must not be empty `` (or `tenant_id`),
  and an unknown argument named in the error: `workload` takes `client_id`
  and `tenant_id` only.
  <!-- tested: crates/plugin-azure/src/functions/tests.rs::bad_arguments_are_refused_naming_the_function -->
- `` remote cache `shared` has `write: true` but no `credential:`, so its uploads would go out unsigned: … ``:
  a cache that writes must name a credential. Give it one, as in
  [Who signs: a credential](#who-signs-a-credential), or `write: false` to
  only read from a public container.
  <!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_writing_plugin_cache_is_refused_at_startup -->
- `` remote cache "shared": authentication failed (…); … The cache has no `credential:`, so its requests are unsigned: … ``:
  the container is private and the cache names no credential, so its
  requests went out unsigned. An `az login`, an account key, a SAS and a
  managed identity do not sign a cache. Give it a credential, as in
  [Who signs: a credential](#who-signs-a-credential).
  <!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_plugin_refusal_names_credential_and_the_kinds -->
- `` `HEPH_AZURE_USE_AZURE_CLI` would choose who signs this cache's requests, and heph does not read it: only the credential the cache names (`credential:`) signs them. Unset it ``
  (or another signing setting under `HEPH_AZURE_` or `HEPH_CACHE_<NAME>_`):
  unset the variable, and give the cache a credential.
  <!-- tested: crates/plugin-azure/src/tests.rs::a_heph_signing_setting_without_a_credential_is_refused -->
- The cache reaches another account or endpoint than you expected: one
  `HEPH_AZURE_*` variable replaces the whole ambient `AZURE_*` environment,
  and `HEPH_CACHE_<NAME>_*` replaces both. Set everything the store needs in
  the one namespace.
- `No matching federated identity record found for presented assertion …`
  (an `AADSTS` error from Entra ID, not heph): the federated credential's
  `issuer`, `subject` or `audiences` do not match the token. The subject is
  usually the culprit: a pull request, another branch or an `environment:`
  each needs its own record. `AADSTS700016` (application not found) means the
  `client_id` or `tenant_id` is wrong.
- On Actions, a missing `id-token: write` leaves the OIDC source
  inapplicable (its hint is ``add `permissions: { id-token: write }` to the
  job``); `heph auth explain` shows it skipped.
