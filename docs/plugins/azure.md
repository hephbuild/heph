# The `azure` plugin

The `azure` plugin holds everything heph knows about Azure:

- The remote cache backend for Azure Blob Storage and ADLS Gen2 (`az://`,
  `adl://`, `azure://`, `abfs://`, `abfss://`).
- The BUILD function `heph.azure.workload`, which presents an OIDC token as an
  Azure federated credential.
- The BUILD function [`heph.azure.blob`](#downloading-azure-blobs), which
  downloads a blob, and `heph.azure.blob_auth`, which presents the credential for
  a private one.

The plugin has no presenter of its own. `heph.azure.workload` is a template that
`auth`'s template presenter renders, and `heph.azure.blob_auth` uses heph's
`http_fetch.bearer`. [docs/CREDENTIALS.md](../CREDENTIALS.md) describes the
credential model under them: the chain, the generic sources and the shapes of a
presentation.

## Setup

The plugin ships as its own cdylib, `plugin-azure`. A workspace needs it if it
calls `heph.azure.*`, or has an Azure cache in `caches:`. Add its manifest to
`plugins:` in `.hephconfig`:

```yaml
plugins:
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/plugin-azure.json
    checksum: sha256:…   # pins the manifest; the manifest pins the cdylib
```

The plugin is not built into heph. `<version>` is a heph release. The
`checksum` is the content of the `plugin-azure.json.sha256` asset, which that
release publishes beside the manifest. For a local build, use `path:` to its
manifest instead of `url:`.

Once the plugin loads, `heph tool plugin list` lists it with its functions and the
cache schemes it serves (`--json`: `cache_backends[].schemes`). `heph inspect
functions` prints the documentation of the functions.

Without the plugin:

- heph refuses a BUILD file that calls `heph.azure.*`, at evaluation;
- an `az://` cache stops every command that uses a remote cache (see
  [Troubleshooting](#troubleshooting)).

### The `az` tool target

Nothing in the plugin runs the Azure CLI. Some recipes below do, in a
credential's `exec` source or in a target that logs in. They name a tool target
that you declare. The builtin `nix` driver gives the same pinned CLI on all three
platforms. It needs `nix` on the host:

```python
# //tools/BUILD
NIXPKGS = "github:NixOS/nixpkgs/<pinned commit>"

# One output, `az`: what `tools` names.
target(name = "az", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.azure-cli"], programs = ["az"])
```

You can also use the CLI already on heph's `PATH`, with `//@heph/bin:az`, heph's
target for a host binary. It can come from a devenv shell, from Homebrew, or from
a GitHub-hosted runner, which ships `az`. Its version is not pinned.

## What the target sees

| Presentation | Environment | Files (`0600`, gone with the sandbox) |
|---|---|---|
| `heph.azure.workload(client_id, tenant_id)` | `AZURE_FEDERATED_TOKEN_FILE` (the token file's path), `AZURE_CLIENT_ID`, `AZURE_TENANT_ID` | `token`: the source's `id_token` |

Azure's `WorkloadIdentityCredential` reads those three variables. So
`DefaultAzureCredential` reads them too, in every Azure SDK (Go `azidentity`,
Python `azure-identity`, .NET, Java, JavaScript). The CLI reads none of them on
its own: a target runs `az login` with them (see
[Recipes](#github-actions-oidc-to-workload-identity-federation)).

## Credentials

### `heph.azure.workload`

**`heph.azure.workload(client_id, tenant_id)`** is a presentation, not a
source: put it in `present`. Both arguments are required, non-empty strings:

- `client_id`: the application (client) ID of the app registration, or of the
  user-assigned managed identity, to which the token is federated.
- `tenant_id`: its directory (tenant) ID.

The presentation is this template:

```python
{
    "files": {"token": "${id_token}"},
    "env":   {"AZURE_FEDERATED_TOKEN_FILE": "${file:token}",
              "AZURE_CLIENT_ID":            "<client_id>",
              "AZURE_TENANT_ID":            "<tenant_id>"},
}
```

It reads `${id_token}` and nothing else, so its source must yield an OIDC
token. Use `heph.gh.actions_id_token(...)` on GitHub Actions, or
`heph.auth.oidc("generic")` where the CI puts a token in `HEPH_OIDC_TOKEN` or
`HEPH_OIDC_TOKEN_FILE`.

heph does not exchange the token. The SDK (or `az login`) exchanges it for an
Azure access token. The SDKs read the file again each time they exchange again,
and heph rewrites the file before the token expires (see
[Refresh ahead](../CREDENTIALS.md#refresh-ahead-files-rewritten-before-they-expire)).
So a long run keeps a valid token.

Azure has no credential-process protocol, so there is no Azure helper
presenter. There is also no such presentation for a laptop. The CLI and the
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

`to_string(expires_on)` is necessary. `expires_on` is a Unix timestamp, but
`expires` reads a JSON number as a duration, and an all-digit string as a
timestamp. `expiresOn` is local time without a zone, which `expires` refuses.
`expires_on` needs Azure CLI 2.54 or later.

`az account get-access-token` prints its cached token. It renews the token only
when fewer than 5 minutes are left (MSAL's threshold), and no flag asks for more.
So an acquired token can have as little as 5 minutes left.

If a target waits longer than that for cpu or a sandbox slot, the token expires
before the target starts. heph then runs the command again, which renews the token
by then. So on a busy build, expect an extra `az` call, not a failure.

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

The first example of a consumer is the CLI. `az login` writes its session under
`AZURE_CONFIG_DIR` (`~/.azure` by default), so the run points that variable into
the sandbox:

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

`az login` exchanges the token once, when it runs.

A program that uses an Azure SDK needs no login step. `DefaultAzureCredential`
finds the three variables and exchanges the file's token itself. It exchanges
again whenever its access token expires. In Go, call
`azidentity.NewDefaultAzureCredential(nil)`. In Python, call
`azure.identity.DefaultAzureCredential()`.

Terraform's `azurerm` provider reads its own names. Map them in the run:
`export ARM_USE_OIDC=true ARM_OIDC_TOKEN_FILE_PATH="$AZURE_FEDERATED_TOKEN_FILE"
ARM_CLIENT_ID="$AZURE_CLIENT_ID" ARM_TENANT_ID="$AZURE_TENANT_ID"`.

On Azure's side, run these once. They are real `az` commands. `acme/app` is the
repository, and the subject names the branch whose jobs may sign in:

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

The token of a pull request has the subject `repo:acme/app:pull_request`. The
token of a job with an `environment:` has `repo:acme/app:environment:<name>`. Each
needs a federated credential of its own.

On Actions, the job needs the token permission and nothing else. heph fetches the
token and writes the file, so `azure/login` is not needed:

```yaml
permissions:
  id-token: write    # heph.gh.actions_id_token
  contents: read
steps:
  - uses: actions/checkout@v4
  - run: heph run //deploy:upload
```

`heph.gh.*` needs the [`gh` plugin](gh.md#setup) in `plugins:` too.

## Downloading Azure blobs

`heph.azure.blob(...)` declares the download of one blob. For a private one,
`heph.azure.blob_auth(...)` presents the credential whose token is sent.

Private downloads need a heph release that has
[`heph.http_fetch.bearer`](../CREDENTIALS.md#hephhttp_fetchbearer): upgrade an
older heph.

<!-- tested: which url and targets it declares, crates/plugin-azure/src/blob_tests.rs; the fetch, crates/e2e/tests/e2e/azure_blob.rs. The download from Azure is untested. -->
```python
# //auth/BUILD
target(
    name = "blob",
    driver = "auth.credential",
    sources = [
        heph.auth.exec(
            [
                "az", "account", "get-access-token",
                "--resource", "https://storage.azure.com/",
                "--query", "{token: accessToken, expires: to_string(expires_on)}",
                "--output", "json",
            ],
            fields = {"token": "token"},
            expires = "expires",
            login = [["az", "login"]],
            tools = ["//tools:az"],
            pass_env = ["AZURE_CONFIG_DIR"],
        ),
    ],
    present = heph.azure.blob_auth("acmetools"),
)

# //third_party/BUILD
heph.azure.blob(
    name = "tool",
    uri = "az://releases@acmetools.blob.core.windows.net/tool.zip",
    sha256 = "<sha256>",
    credentials = ["//auth:blob"],
    extract = True,
)
```

The token must be for the audience `https://storage.azure.com/`. The command
above asks for it with `--resource`, and
[An Azure access token as a source](#an-azure-access-token-as-a-source)
explains the rest of the command. In CI, run it after `azure/login`.
[The `az` tool target](#the-az-tool-target) declares `//tools:az`.

The identity needs the role **Storage Blob Data Reader** on the container or
the account. The roles Owner and Contributor do not let a token read blobs.

### `heph.azure.blob`

It returns the main target's address. It declares an `http_fetch` and, with
`extract = True`, an `archive.extract`. The arguments of its own:

| Argument | Default | Meaning |
|---|---|---|
| `uri` | required | `az://container@account.blob.core.windows.net/blob`. Write the name as Azure lists it, and do not percent-encode it. The blob's https URL works too, percent-encoded as Azure shows it, without a SAS. The container of a blob directly under the host is `$root`. |
| `version_id` | none | One version of the blob: the `versionId` that `az storage blob list --include v` prints. |
| `endpoint` | none | Another address of the account: one in a sovereign cloud (`https://acmetools.blob.core.chinacloudapi.cn`), a private one, or an emulator (`http://127.0.0.1:10000/devstoreaccount1`). It replaces the host in `uri`, and may hold a port and a path. The `blob.core.windows.net` address of another account is refused. Give `blob_auth` the same one. |
| `unpinned` | `False` | Says that the content cannot be pinned, which silences the warning about a missing `sha256` ([what that asserts](../CREDENTIALS.md#every-fetch)). |

`name`, `sha256`, `extract`, `format`, `strip_components`, `include`,
`support_files`, `executable`, `max_bytes`, `max_entries`, `out`,
`credentials` and `cache` are the ones `heph.gh.release_asset` takes, described in
[GH_RELEASES.md](../GH_RELEASES.md) and by `heph inspect functions`. The file's
own name is the last segment of the blob's name. `credentials` takes one
credential. Without it the request is anonymous, and heph uses no identity of
the machine.

**Pin a private blob with `sha256`.** `version_id` alone does not pin. It
selects the bytes, but only `sha256` checks them. Without `sha256`, the bytes
that one identity gets are cached for every identity. If you do not know the
hash, leave `sha256` out on the first run. The warning then prints it.

**A pinned private blob is stored in the remote cache**, for everyone who can
read that cache. `cache = {"remote": False}` keeps it on the machine.

### `heph.azure.blob_auth`

`heph.azure.blob_auth(account, endpoint = None)` is a presentation: put it in
`present`. `blob_auth("acmetools")` is short for
`heph.http_fetch.bearer(["acmetools.blob.core.windows.net"])`. With `endpoint`
it covers that server's host and port instead. The token goes over `https`
only, except to a loopback host. A URL anywhere else fails. It is never fetched
without the credential.

Azure takes a token only in a request with an `x-ms-version` header.
`heph.azure.blob` sets that header. A plain `http_fetch` of a blob's URL must
name it: `headers = {"x-ms-version": "2023-11-03"}`.

`account` and `endpoint` here only say where the token may go, so they are in
no cache key. The blob's URL is in the key.

### Limits

- **SAS and account keys** are not supported. A `uri` with a query is refused.
- **An account outside `blob.core.windows.net`** needs `endpoint`: a sovereign
  cloud, a private address, or an account with a DNS zone in its host.
- **OIDC tokens as a source.** Azure Storage takes an access token, and heph
  does not exchange an OIDC token for one. In CI, use `azure/login`, as above.
- **Snapshots and customer-provided encryption keys** are not supported.

### Troubleshooting blob downloads

| What you see | What to do |
|---|---|
| `HTTP 401 NoAuthenticationInformation`, and ``the target names no `credentials` `` | The blob is private, or there is no such container. Check `uri`, then add `credentials`. |
| ``credential //auth:blob via exec(az from //tools:az): `az` exited with code …`` | `az` printed no token, and its own message follows. If the login expired, sign in again: `heph auth login //auth:blob`. In CI, rerun the login step. |
| `HTTP 401` with a credential | The server does not accept the token. Check that it is for `https://storage.azure.com/`, then sign in again: `heph auth login //auth:blob`. In CI, rerun the login step. |
| `HTTP 403` with a credential | The identity [may not read the blob](#downloading-azure-blobs), or the account's firewall refuses this machine. `heph auth explain //auth:blob` shows which source won. |
| `HTTP 404` | No such container, blob or version. |
| `the credential covers acmetools.blob.core.windows.net, not …` | The blob is in another account or has an `endpoint`. Correct the account in `blob_auth` or in `uri`, and give both the same `endpoint`. For blobs of two accounts, use `present = heph.http_fetch.bearer(["acmetools.blob.core.windows.net", "acmedata.blob.core.windows.net"])`, or declare a credential for each account. |
| `` `endpoint` is …, the address of the account … `` | `endpoint` names another account than `uri` or `blob_auth`. Name the same account in both. |
| ``no credential in `credentials` can authenticate GET to …`` | The credential is presented with `heph.azure.workload`. It holds an OIDC token, which Azure Storage does not take. Declare a credential whose source yields an access token, as [above](#downloading-azure-blobs). |
| `` `uri` has a `?`: it takes no query, so no SAS `` | Drop everything from the `?` on. Name a version with `version_id`, and use `credentials` for a private blob. |
| `` the host in `uri` is not `<account>.blob.core.windows.net` `` | Keep that host in `uri`, also for an account in another cloud. Give the other cloud's address in `endpoint`. |

## Remote cache

An Azure cache is an `az://` URI that names the container, the storage account and
a prefix in the container:

```yaml
# .hephconfig
caches:
  shared:
    uri: az://heph-cache@acmecache.blob.core.windows.net/main
    credential: //auth:cache    # a cache that writes needs one (below)
```

- `acmecache.dfs.core.windows.net` (ADLS Gen2) works the same.
- `az://<container>/<prefix>` with no account also works. The account then comes
  from `AZURE_STORAGE_ACCOUNT_NAME` (or `HEPH_AZURE_ACCOUNT_NAME`, below).
- `adl://`, `azure://`, `abfs://` and `abfss://` are the other schemes that
  object_store reads. `abfss://<filesystem>@<account>.dfs.core.windows.net/<path>`
  is Hadoop's form.

**No `endpoint` or `region`.** The backend takes no cache option. It refuses
either one, and does not ignore it. Set an emulator or a sovereign cloud in the
environment instead (`HEPH_AZURE_ENDPOINT`, `HEPH_AZURE_USE_EMULATOR`).

**The `https://` hosts are claimed.** With the plugin configured, heph refuses a
cache written as `https://` on Blob Storage, ADLS Gen2 or Microsoft Fabric when
the engine starts. A plain HTTP cache would send unsigned requests to it. The
error gives the `az://` form:

| Written as | Write it as |
|---|---|
| `https://<account>.blob.core.windows.net/<container>/<path>` | `az://<container>@<account>.blob.core.windows.net/<path>` |
| `https://<account>.dfs.core.windows.net/<filesystem>/<path>` | `az://<filesystem>@<account>.dfs.core.windows.net/<path>` |
| `https://<workspace>.dfs.fabric.microsoft.com/<item>/<path>` (and `blob.fabric.microsoft.com`) | `az://<item>@<workspace>.dfs.fabric.microsoft.com/<path>` |

<!-- tested: crates/e2e/tests/e2e/cache_backend_plugin.rs::a_cloud_store_host_behind_https_is_refused_by_its_plugin -->

`heph tool plugin list` shows these suffixes under `azure`'s backend (`--json`:
`cache_backends[].https_hosts`).

Without the plugin, such a URI is a plain HTTP cache, like any `https://` one.
Nothing refuses it at the start, and its requests go out unsigned. A container
that is not public answers 403 (or 401) at the first lookup. heph then turns the
cache off for the run with an `authentication failed` warning. The warning says
that the cache has no `credential:` and names the plugin's scheme. Configure the
plugin, or write the cache as `az://`.
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_https_refusal_hints_at_a_plugin_scheme -->

### Who signs: nobody, without a credential

A cache's `credential:` is the only thing that signs its requests. The
backend reads no identity of its own. It ignores:

- the login of the `az` CLI;
- an account key, SAS, client secret or bearer token
  (`AZURE_STORAGE_ACCOUNT_KEY`, `AZURE_STORAGE_SAS_KEY`, `AZURE_CLIENT_SECRET`,
  `AZURE_STORAGE_TOKEN`);
- a federated token file (`AZURE_FEDERATED_TOKEN_FILE`);
- a managed identity.
<!-- tested: crates/plugin-azure/src/tests.rs::an_uncredentialed_cache_sends_unsigned_requests_ignoring_ambient_credentials -->

A cache with no `credential:` sends its requests unsigned. It can still read a
container with public read access: give that cache `write: false`. A cache writes
by default. heph refuses one that writes with no `credential:` when the command
starts, before any target runs:

```
remote cache `shared` has `write: true` but no `credential:`, so its uploads would go out unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig, or set `write: false` on the cache to only read from it
```
<!-- tested: crates/bin-e2e/tests/cache_backend.rs::each_cloud_plugin_serves_its_scheme_to_a_strict_command -->

A private container refuses the first lookup of a read-only cache. heph then
turns the cache off for the rest of the run:

```
remote cache "shared": authentication failed (…); builds continue without it for the rest of this run. The cache has no `credential:`, so its requests are unsigned: to sign them, name an `auth.credential` target with `bearer` material as `credential:` under the cache in .hephconfig
```
<!-- tested: crates/plugin-azure/src/tests.rs::a_private_container_refusing_an_unsigned_cache_is_an_auth_failure -->
<!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_plugin_refusal_names_credential_and_the_kinds -->

Give the cache a credential, as in the next section.

### Where the store is: the environment

The backend reads where the account and container are, and how to reach them,
from heph's environment. It uses one namespace only, the most specific one that
sets anything:

1. `HEPH_CACHE_SHARED_*`: this cache only.
2. `HEPH_AZURE_*`: every Azure cache.
3. `AZURE_*`, the usual Azure variables.

The suffix is one of object_store's names for the setting. The short names have no
`AZURE_STORAGE_`. For example, `HEPH_AZURE_ACCOUNT_NAME` is
`AZURE_STORAGE_ACCOUNT_NAME`. `HEPH_AZURE_AZURE_STORAGE_ACCOUNT_NAME` works too,
but `HEPH_AZURE_STORAGE_ACCOUNT_NAME` does not.

The backend reads these settings:

- `ACCOUNT_NAME`, `CONTAINER_NAME`, `ENDPOINT`, `USE_EMULATOR` and
  `USE_FABRIC_ENDPOINT`;
- `SKIP_SIGNATURE`, `DISABLE_TAGGING` and `ENCRYPTION_KEY`;
- object_store's HTTP client options (`PROXY_URL`, `TIMEOUT` and similar ones).

heph refuses a name under `HEPH_AZURE_` that is not a setting. It does not ignore
it.

In heph's namespaces, some settings would choose who signs:
`HEPH_AZURE_ACCOUNT_KEY`, `HEPH_AZURE_SAS_KEY`, `HEPH_AZURE_CLIENT_ID`,
`HEPH_AZURE_CLIENT_SECRET`, `HEPH_AZURE_TOKEN`, `HEPH_AZURE_USE_AZURE_CLI`, or the
same under `HEPH_CACHE_<NAME>_`.

- On a cache with no `credential:`, heph refuses such a setting. Someone set it
  for heph on purpose, and heph does not read it. The cache is off from its first
  use, with a warning that names the variable:
  `` `HEPH_AZURE_USE_AZURE_CLI` would choose who signs this cache's requests, and heph does not read it: only the credential the cache names (`credential:`) signs them. Unset it ``.
  <!-- tested: crates/plugin-azure/src/tests.rs::a_heph_signing_setting_without_a_credential_is_refused -->
- On a cache with a `credential:`, heph ignores such a setting.
  <!-- tested: crates/plugin-azure/src/tests.rs::a_credentialed_cache_signs_with_the_hosts_token -->

### Who signs: a credential

With `credential:`, the cache signs with that credential's bearer token. It
reads no credential from the environment. The backend asks heph for the token on
each request. So after heph refreshes a token, the next request carries the new
one:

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
preinstalled `az`. `present` is there for a target that names the credential. The
cache reads the material, not the presentation.

The identity needs a data-plane role on the account, such as
`Storage Blob Data Contributor`. For a read-only cache, with `write: false`,
`Storage Blob Data Reader` is enough.

The material expires with the token, after about an hour. heph then runs the
laptop source again in place. The CI source names a credential of its own, so heph
cannot run it again under a target's lock. The cache skips that one operation, and
the next target that misses locally fetches the token again (see
[Remote caches](../CREDENTIALS.md#remote-caches)).

### Migrating from ambient credentials

In older versions, an Azure cache signed with the machine's own identity: an
`az login`, a managed identity, or an account key. Such a cache now sends its
requests unsigned.

To keep the `az` login each machine already has, name a credential that asks the
host's `az` for a storage token:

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

The source has no `tools`, so it runs the `az` on heph's `PATH`. It reads the login
that `az` keeps under `AZURE_CONFIG_DIR` when your shell sets that variable, and
under `~/.azure` otherwise. The value keys the stored token, so with another config
directory, heph fetches a new token.

- **GitHub Actions**: `azure/login` runs `az login` on the runner, so the same
  source works with no other step.
- **A machine with a managed identity**: run `az login --identity` once.
- **An account key or SAS** has no replacement: the cache takes `bearer` material
  only.

[Migrating a cloud cache from ambient credentials](../CREDENTIALS.md#migrating-a-cloud-cache-from-ambient-credentials)
says what the command sees, and how to read the warning when it still fails.

## Troubleshooting

- `heph tool plugin list` shows whether `azure` loaded and that it serves `az://`.
  `heph auth explain //auth:azure` prints the chain: each source, why heph skipped
  it, and which one won. It also compares what the source yields with what the
  presentation reads.
- The plugin is not configured, for a cache:

  ```
  remote cache `shared` uses the scheme `az://`, which no configured plugin provides: add the plugin that provides `az://` to `plugins:` in `.hephconfig` (its environment variables are read by that plugin once it is configured), or remove the cache `shared` from `caches:` (`heph tool plugin list` lists what each configured plugin provides; see "Who serves a cache's scheme" in docs/CREDENTIALS.md)
  ```
  <!-- tested: crates/bin-e2e/tests/cache_backend.rs::each_cloud_plugin_serves_its_scheme_to_a_strict_command -->

  and for a function, `heph.azure.workload: no plugin named "azure"; …`.
  Add the `plugins:` entry from [Setup](#setup).
- `` `endpoint` is not a setting of the backend that serves az://…: it takes none ``
  (or `` `region` ``): drop the option; see [Remote cache](#remote-cache).
  <!-- tested: crates/plugin-azure/src/tests.rs::endpoint_or_region_on_an_azure_scheme_is_rejected -->
- `` unknown remote cache setting `HEPH_AZURE_ACOUNT_NAME`: `HEPH_AZURE_` is heph's own namespace, and `acount_name` is not a setting this store understands; remove it, or see the store's documentation for its settings ``:
  a misspelt variable. heph checks `HEPH_CACHE_<NAME>_…` the same way.
  <!-- tested: crates/plugin-azure/src/tests.rs::an_unknown_scoped_setting_is_rejected_by_name -->
- `` remote cache uri https://acmecache.blob.core.windows.net/heph-cache/main is a cloud object store's own host over https://, which a plain HTTP cache would reach without signing: write it as `az://heph-cache@acmecache.blob.core.windows.net/main`, which the cache backend `azure` serves … ``:
  write the `uri` as it says.
- `` the cache credential has no bearer material: it yields access_key_id, secret_access_key; an Azure cache accepts bearer (`token`) ``:
  the cache's credential yields another kind. Give its source `kind = "bearer"`
  and a field map that names `token`, as above. The error names the fields, never
  their values.
  <!-- tested: crates/plugin-azure/src/tests.rs::material_of_another_kind_is_refused_naming_its_fields -->
- `` heph.azure.workload: `client_id` must not be empty `` (or `tenant_id`): give
  the argument a value. heph also refuses an unknown argument, and the error names
  it. `workload` takes `client_id` and `tenant_id` only.
  <!-- tested: crates/plugin-azure/src/functions/tests.rs::bad_arguments_are_refused_naming_the_function -->
- `` remote cache `shared` has `write: true` but no `credential:`, so its uploads would go out unsigned: … ``:
  a cache that writes must name a credential. Give it one, as in
  [Who signs: a credential](#who-signs-a-credential), or `write: false` to
  only read from a public container.
  <!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_writing_plugin_cache_is_refused_at_startup -->
- `` remote cache "shared": authentication failed (…); … The cache has no `credential:`, so its requests are unsigned: … ``:
  the container is private and the cache names no credential, so its
  requests are unsigned. An `az login`, an account key, a SAS and a
  managed identity do not sign a cache. Give it a credential, as in
  [Who signs: a credential](#who-signs-a-credential).
  <!-- tested: crates/engine/src/engine/remote_cache.rs::an_unsigned_plugin_refusal_names_credential_and_the_kinds -->
- `` `HEPH_AZURE_USE_AZURE_CLI` would choose who signs this cache's requests, and heph does not read it: only the credential the cache names (`credential:`) signs them. Unset it ``
  (or another signing setting under `HEPH_AZURE_` or `HEPH_CACHE_<NAME>_`):
  unset the variable, and give the cache a credential.
  <!-- tested: crates/plugin-azure/src/tests.rs::a_heph_signing_setting_without_a_credential_is_refused -->
- The cache reaches another account or endpoint than you expected: one
  `HEPH_AZURE_*` variable replaces all the usual `AZURE_*` variables, and
  `HEPH_CACHE_<NAME>_*` replaces both. Set everything the store needs in one
  namespace.
- `No matching federated identity record found for presented assertion …`
  (an `AADSTS` error from Entra ID, not heph): the federated credential's
  `issuer`, `subject` or `audiences` do not match the token. The subject is
  the usual cause: a pull request, another branch or an `environment:`
  each needs its own federated credential.
- `AADSTS700016` (application not found): the `client_id` or `tenant_id` is wrong.
- On Actions without `id-token: write`, the OIDC source does not apply. Its hint
  is ``add `permissions: { id-token: write }` to the job``. `heph auth explain`
  shows that heph skipped it.
