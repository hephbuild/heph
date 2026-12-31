# The `gh` plugin

The `gh` plugin holds what heph knows about GitHub. For credentials, it has:

- the `gh.git` presenter, which is git's credential helper
- the sources `heph.gh.cli_token`, `heph.gh.job_token`,
  `heph.gh.actions_id_token` and `heph.gh.app_token`
- the presentations `heph.gh.present`, `heph.gh.git` and `heph.gh.netrc`
- the `gh.actions` CI detector, for `when = "ci:gh.actions"`
- the `gh.actions` identity-token provider, for `heph.auth.oidc("gh.actions")`

It also fetches release assets ([docs/GH_RELEASES.md](../GH_RELEASES.md)) and
reports to GitHub Actions ([docs/GHA_REPORTING.md](../GHA_REPORTING.md)). A hook
does the reporting, and is off by default. Its options are under
[Options, and when the hook runs](../GHA_REPORTING.md#options-and-when-the-hook-runs).
The credential model is in [docs/CREDENTIALS.md](../CREDENTIALS.md).

## Setup

The plugin ships as its own cdylib, `plugin-gh`. A workspace needs it if it does
one of these:

- it calls `heph.gh.*`
- it writes `heph.auth.oidc("gh.actions")` or `when = "ci:gh.actions"`
- it presents through a `helper` that names `"gh.git"`

Such a workspace adds the plugin's manifest to `plugins:` in `.hephconfig`:

```yaml
plugins:
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/plugin-gh.json
    checksum: sha256:…   # pins the manifest; the manifest pins the cdylib
```

The plugin is not built into heph. `<version>` is a heph release. The `checksum`
is the content of the `plugin-gh.json.sha256` asset, which that release publishes
beside the manifest. For a local build, write `path:` to its manifest instead of
`url:`.

`heph tool plugin list` lists the plugin once it loads, with its functions
(`heph.gh.cli_token`, …). `heph inspect functions` prints the documentation of
each function.

Without the plugin, heph refuses:

- a BUILD file that calls `heph.gh.*`, at evaluation
- a `ci:gh.actions` or `oidc("gh.actions")`, because it names no registered
  detector or provider (see [The chain](../CREDENTIALS.md#the-chain) and
  [Vendor functions](../CREDENTIALS.md#vendor-functions))
- a consumer of a credential that presents through `gh.git`, before anything is
  acquired (see
  [What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins))

The `gh` CLI, for `heph.gh.cli_token`, comes from a tool target you declare
(`tools`), never from the host. The same holds for `git`, for a target that
clones. A target's `PATH` holds its own tools and heph's builtins, not the
directories of the host.

### The `gh` and `git` tool targets

The builtin `nix` driver gives the same pinned CLIs on all three platforms
(it needs `nix` on the host):

```python
# //tools/BUILD
NIXPKGS = "github:NixOS/nixpkgs/<pinned commit>"

# One output each, `gh` and `git`: what `tools` names.
target(name = "gh", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.gh"], programs = ["gh"])
target(name = "git", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.git"], programs = ["git"])
```

Other ways:

- **GitHub's own release.** It has one asset per platform. Declare them with
  `heph.gh.release_asset` and `heph.core.matrix` (see
  [Per-platform assets](../GH_RELEASES.md#per-platform-assets)). `include`
  keeps only `bin/gh`, so the unpacked directory is a tool:

  ```python
  # //tools/BUILD
  GH = {
      "linux/amd64":  ("gh_2.40.0_linux_amd64.tar.gz", "<sha256>"),
      "linux/arm64":  ("gh_2.40.0_linux_arm64.tar.gz", "<sha256>"),
      "darwin/arm64": ("gh_2.40.0_macOS_arm64.zip",    "<sha256>"),
  }

  def _gh(platform):
      asset, sha = GH[platform]
      return heph.gh.release_asset(
          name             = "gh." + platform.replace("/", "-"),
          repo             = "cli/cli",
          tag              = "v2.40.0",
          asset            = asset,
          sha256           = sha,
          extract          = True,
          strip_components = 1,
          include          = "bin/gh",
      )

  GH_TOOL = heph.core.matrix(
      axes    = {"platform": ["linux/amd64", "linux/arm64", "darwin/arm64"]},
      cell    = _gh,
      default = {"platform": heph.core.os() + "/" + heph.core.arch()},
  )
  # GH_TOOL.default is this machine's gh: `tools = GH_TOOL.default`,
  # or `tools = [GH_TOOL.default]`
  ```

- **The CLI already on heph's `PATH`** (a devenv shell, Homebrew). Write
  `tools = "//@heph/bin:gh"`, which is heph's target for a program of the host.
  `//@heph/bin:git` does the same for git. Nothing is pinned: each machine runs
  the version it has.

## What the target sees

| Presentation | Environment | Files |
|---|---|---|
| `heph.gh.present(hosts)` | `GH_TOKEN` (the token), plus the `git` helper's variables below | none |
| `heph.gh.git(hosts)` | `GIT_CONFIG_COUNT` (one per host, across every `gh.git` credential of the target), `GIT_CONFIG_KEY_<n>` = `credential.https://<host>.helper`, `GIT_CONFIG_VALUE_<n>` = `!<heph> __auth-helper gh.git --socket … --token …` | none |
| `heph.gh.netrc(hosts)` | `NETRC` | a `0600` netrc file, deleted with the sandbox |

heph writes no gitconfig, and never reads or changes the developer's own. git
(2.31 or later) reads the `GIT_CONFIG_*` variables as configuration, so the
helper exists only for the target's processes.

When git needs a password for one of `hosts` over HTTPS, it runs that
`heph __auth-helper gh.git` command. The helper only forwards git's request to
the heph process that runs the target. That process answers with:

- `username`: `x-access-token`, unless the material has a `username`
- `password`: the token
- `password_expiry_utc`, only when the material expires, so that git asks again
  after that time

The callback works only while the target runs (see
[The callback asks the run, not the chain](../CREDENTIALS.md#the-callback-asks-the-run-not-the-chain)).

`GH_TOKEN` is the `gh` CLI's own variable and wins over any stored login.
heph sets it from the material the run started with.

## Credentials

### Functions

Each of GitHub's functions, except `app_token`, returns the same dict as the
`heph.auth.*` function it stands for:

| Function | Expands to | Yields | Applies |
|---|---|---|---|
| `heph.gh.cli_token(tools, bin = "gh", hostname = None, pass_env = ["GH_CONFIG_DIR", "GH_HOST"])` | `heph.auth.exec([bin, "auth", "token"], tools = tools, pass_env = pass_env)` (`tools` is one address or a list, in order), with `gh auth login` as its `login`. Both commands get `--hostname` when `hostname` is given | `bearer`, with no expiry, so it is never written to disk | wherever `bin` runs |
| `heph.gh.job_token()` | `heph.auth.env(["GITHUB_TOKEN"], kind = "bearer")` | `bearer` | `when = "env:GITHUB_ACTIONS"` |
| `heph.gh.actions_id_token(audience = None)` | `heph.auth.http("$ACTIONS_ID_TOKEN_REQUEST_URL&audience=<audience, percent-encoded>", headers = {"Authorization": "Bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN"}, fields = {"id_token": "value"}, expires = {"jwt_exp": "value"})` | `id_token`. It is read through the job's environment, so it is never written to disk. It expires at the JWT's `exp` | `when = "env:GITHUB_ACTIONS"`. The hint names `permissions: { id-token: write }` |
| [`heph.gh.app_token(app_id, private_key_env, owner, …)`](#hephghapp_token) | the plugin's own source, `gh.app_token` | `bearer`. It is derived from a host variable, so it is never written to disk. It expires at GitHub's `expires_at`, one hour after the request | wherever the variable that `private_key_env` names is set |
| `heph.gh.present(hosts = "github.com")` | a presentation: `GH_TOKEN` and the `git` helper | — | — |
| `heph.gh.git(hosts)` | a presentation: the `git` helper for `hosts` | — | — |
| `heph.gh.netrc(hosts)` | a presentation: `heph.auth.netrc(hosts, login = "x-access-token")`, with the same value and the same key. `hosts` is positional, and is one host or a list. The default is `api.github.com` | — | — |

`heph.gh.present` returns the same presentation as `heph.auth.github` of older
heph versions. So the two spellings make the same key.

`heph.gh.cli_token`'s `pass_env` gives host variables to `gh` by name, as
`heph.auth.exec`'s `pass_env` does. The default is the two variables that choose
which login `gh auth token` prints:

- `GH_CONFIG_DIR` is the directory in which gh keeps its logins.
- `GH_HOST` is the server when `hostname` is not given. With `hostname`, the flag
  wins.

So heph reads the login that your shell selects. `GH_TOKEN` and
`GH_ENTERPRISE_TOKEN` hold a token, and heph never passes them by default. To
read a token from a variable, use `heph.auth.env`. A list replaces the default,
and `pass_env = []` passes no variable. The function takes no `env`. If you write
out a `heph.auth.exec` with both, `env` wins for a name that both set.

`heph.gh.actions_id_token` uses the `http` source's
[`expires = {"jwt_exp": …}`](../CREDENTIALS.md#http-and-socket-one-request-whose-response-is-the-credential).
The token's `exp` claim says when to request a new one. heph parses the claim and
never verifies it. The source reads the job's environment, so the job needs
`permissions: { id-token: write }`. The other cloud plugins take its token as a
subject token
([`heph.aws.web_identity`](aws.md#hephawsprocess-and-hephawsweb_identity),
[`heph.gcp.workload_identity`](gcp.md#hephgcpworkload_identity)).

### `heph.gh.app_token`

This source yields an installation access token of a GitHub App. The token is a
bearer that reaches the repositories the app is installed on, in any
organization. It needs no personal token, and no CI step that creates one.

```python
heph.gh.app_token(
    app_id          = "123456",
    private_key_env = "GH_APP_PRIVATE_KEY",
    owner           = "acme",
    repositories    = ["private-tool"],
    permissions     = {"contents": "read"},
)
```

On GitHub, once:

1. [Register the app](https://docs.github.com/en/apps/creating-github-apps/registering-a-github-app/registering-a-github-app)
   with the repository permissions its consumers need: **Contents: read** for
   a release asset or a `git` fetch.
2. Install it on `owner`, and select the repositories it may reach.
3. On the app's settings page, note its App ID (or client id) and generate a
   private key, which is a `.pem` file.
4. Store that file's content as a secret. Wherever heph runs, export it as the
   variable that `private_key_env` names.

| Argument | |
|---|---|
| `app_id` | The app's id, or its client id (`Iv23…`), as a string |
| `private_key_env` | The *name* of the host variable that holds the app's private key. The key is the PEM file that GitHub generates on the app's settings page (PKCS#1; PKCS#8 works too). Its line breaks may be written `\n`, for a secret store that keeps one line |
| `owner` | The organization or user the app is installed on |
| `repositories` | One name or a list, without the owner. If you leave it out: every repository the installation can access |
| `permissions` | A dict from API name to `read`, `write` or `admin`. If you leave it out: every permission the installation has |
| `api_url` | The REST API's base URL. The default is `https://api.github.com`. On GitHub Enterprise Server it is `https://<host>/api/v3`. It must be `https`, except for a loopback address |

The function takes `when`, `present` and `hint`, like every source. It does not
take `credentials`. Other sources give those to the command they run, and this
source runs no command. So the key can come only from its variable, not from
another credential.

heph refuses an empty `repositories` or `permissions`, because GitHub reads an
empty one as "no limit". To have no limit, leave the argument out.

The function declares the plugin's own source, not a `heph.auth.*` one, because
no generic source can sign:

```python
{"kind": "gh.app_token",
 "config": {"app_id": "123456", "private_key_env": "GH_APP_PRIVATE_KEY", "owner": "acme",
            "repositories": ["private-tool"], "permissions": {"contents": "read"},
            "api_url": "https://api.github.com"}}
```

- **It applies where its variable is set** and not empty. The probe does not
  look at the key and uses no network. So a bad key fails the credential, and
  the chain does not go on to the next source.
- **Acquiring makes two or three requests.** The first is
  `GET /orgs/{owner}/installation`, then `/users/{owner}/installation` when no
  organization answers. The last is `POST /app/installations/{id}/access_tokens`
  with the scope above.
  - An RS256 JWT signs them. It is issued one minute in the past and expires
    after nine minutes.
  - As for `heph.auth.http`, heph follows no redirect and uses no proxy.
  - A request that has not answered in 30s fails. One that answers slowly can
    take up to a minute.
- **It expires** at the response's `expires_at`, one hour later. heph requests
  another token shortly before that time. So a run longer than an hour works
  through the `gh.git` helper, which asks again. `GH_TOKEN` in a running process,
  like every presented variable, keeps the token the run started with.
- **heph writes neither the key nor the token to its credential store.** The
  material derives from a host variable (see
  [Caching acquired material](../CREDENTIALS.md#caching-acquired-material)), so
  each `heph` process requests its own token.
  - In a credential's own resolution key, a digest of the public half tells one
    key from another. heph hashes the private key nowhere, and no target's cache
    key holds any of it.
  - A presentation still gives the token to the target. `heph.gh.netrc` does so
    in a `0600` file for the run.
- **No error quotes a secret**: not the key, the JWT, the token, or a response
  body.

### The `gh.actions` CI detector

The plugin registers the CI detector `gh.actions`, which matches when
`GITHUB_ACTIONS=true`. Like every plugin component, its name is
`<plugin>.<local>`. The bare `actions` and the older `github_actions` name no
detector, and heph refuses them at evaluation.

`when = "ci:gh.actions"` asks only this detector. Plain `when = "ci"` holds when
it matches (see `when` under [The chain](../CREDENTIALS.md#the-chain)).

### The `gh.actions` identity-token provider

The plugin declares the identity-token provider `actions`. Like every plugin
component, you refer to it with the plugin's name: `gh.actions`. It stands for
`heph.gh.actions_id_token`, so `heph.auth.oidc("gh.actions", …)` calls that
function with the same arguments. A call must name the provider, because
`heph.auth.oidc` has no default one (see
[Vendor functions](../CREDENTIALS.md#vendor-functions)). Its declaration
(`IdTokenProvider`):

```json
{"name": "actions", "function": "actions_id_token"}
```

The resolution key of this source is the key of its `http` request. Older heph
versions had another key, and the difference costs nothing. heph never stores the
token, because it comes from the job's environment, so every run requests a new
one.

### The `gh.git` presenter

| Presenter | How it is presented | Wire shape |
|---|---|---|
| `gh.git` | `GIT_CONFIG_COUNT` + `GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n`, so heph writes no gitconfig and never changes the developer's own | `key=value` lines that end with a blank line, including `password_expiry_utc` |

`gh.git` writes no file. It owns the `GIT_CONFIG_` environment prefix: no other
presenter may produce a name under it. git also sends it `store` and `erase`
requests. It answers them with nothing and changes nothing, because the material
belongs to the chain, not to the tool. A helper names it `"gh.git"`. Older heph
versions called it the `"git"` dialect.

## Recipes

### One credential: `gh auth token` on a laptop, `GITHUB_TOKEN` on Actions

<!-- tested (the pieces, not this chain): crates/plugin-gh/src/credential.rs::function_tests::{job_token_is_a_bearer_over_github_token_inside_actions, cli_token_runs_gh_auth_token_from_the_tool, present_is_gh_token_plus_the_git_helper}; crates/e2e/tests/credential.rs::{gh_cli_token_has_no_expiry_and_stays_off_disk, ci_gh_actions_asks_the_gh_plugins_detector} -->
```python
# //auth/BUILD
GITHUB = [
    # GitHub Actions: the job's token. The workflow exports it (below).
    heph.gh.job_token(when = "ci:gh.actions"),
    # Laptop: whatever `gh auth login` stored.
    heph.gh.cli_token(tools = "//tools:gh"),
]

github = target(
    name    = "github",
    driver  = "auth.credential",
    sources = GITHUB,
    present = heph.gh.present(),   # GH_TOKEN, and git's helper for github.com
)

# //release/BUILD
target(
    name        = "notes",
    driver      = "bash",
    credentials = ["//auth:github"],
    tools       = ["//tools:gh"],
    run         = "gh release view v1.2.0 --repo acme/app --json body --jq .body > $OUT",
    out         = "notes.md",
    cache       = False,   # live state: a release's notes can be edited
)
```

Both sources yield `bearer`, which `heph.gh.present` takes. `job_token`
applies under `env:GITHUB_ACTIONS` by default. `when = "ci:gh.actions"` asks the
plugin's detector instead (`GITHUB_ACTIONS=true`). Both work.

Signing in on a laptop:

```sh
heph auth status                   # one row per credential; non-zero unless all are ok
heph auth login //auth:github      # runs `gh auth login` from //tools:gh
```

A build never signs in. `gh auth token` reports no expiry, so heph asks for the
token on every run and never writes it to disk.

On Actions, `GITHUB_TOKEN` is not in a step's environment unless the workflow
puts it there. The workflow's `permissions` limit what the token may do:

```yaml
permissions:
  contents: read
env:
  GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
steps:
  - uses: actions/checkout@v4
  - run: heph run //release:notes
```

The job token reaches only the repository the workflow runs in. For another
private repository, there are two ways:

- Use a GitHub App
  ([below](#a-github-app-private-repositories-of-another-organization)).
- Use a fine-grained personal access token that can read the repository. Store
  it as a secret, export it under another name, and put a source for it first:
  `heph.auth.env(["ORG_TOKEN"], kind = "bearer", when = "ci:gh.actions")`.

### A GitHub App: private repositories of another organization

The job token reaches only its own repository. An app installed on the other
organization can read what that organization lets it read. Its token works
wherever a bearer does:

<!-- tested: crates/e2e/tests/credential.rs::{gh_app_token_fetches_a_private_release_asset, gh_app_token_is_minted_again_once_it_expires, gh_app_token_failures_reach_the_consumer}; the git helper, crates/plugin-gh/src/app_token/tests.rs::the_git_helper_presents_the_token_and_its_expiry -->
```python
# //auth/BUILD
ACME = [
    # CI: the app's key is a secret of this repository.
    heph.gh.app_token(
        app_id          = "123456",
        private_key_env = "GH_APP_PRIVATE_KEY",
        owner           = "acme",
        repositories    = ["private-tool"],
        permissions     = {"contents": "read"},
        when            = "ci",
    ),
    # Laptop: your own login.
    heph.gh.cli_token(tools = "//tools:gh"),
]

# For heph.gh.release_asset and http_fetch.
target(name = "acme_api", driver = "auth.credential", sources = ACME,
       present = heph.gh.netrc())

heph.gh.release_asset(
    name        = "private_tool",
    repo        = "acme/private-tool",
    tag         = "v1.0",
    asset       = "tool-linux-amd64",
    sha256      = "…",
    credentials = [":acme_api"],
)
# For git, go and gh.
target(name = "acme", driver = "auth.credential", sources = ACME,
       present = heph.gh.present())
```

```yaml
env:
  GH_APP_PRIVATE_KEY: ${{ secrets.GH_APP_PRIVATE_KEY }}
```

GitHub passes no secret to a pull request from a fork. The variable is empty
there, so heph skips the source. The chain then tries `cli_token`, which fails
on a runner where nobody ran `gh auth login`.

### Private repositories over HTTPS: `git clone` and `go mod download`

`heph.gh.git` presents only the git helper, for the hosts it names. A target
that only runs git needs nothing more:

<!-- tested: the presentation, crates/e2e/tests/credential.rs::the_git_helper_is_environment_only; the helper as git runs it, crates/bin-e2e/tests/auth_helper.rs::the_git_helper_answers_the_protocol_as_a_process -->
```python
# //auth/BUILD
target(
    name    = "git",
    driver  = "auth.credential",
    sources = GITHUB,                     # the chain above
    present = heph.gh.git(["github.com"]),
)

# //third_party/lib/BUILD
target(
    name        = "src",
    driver      = "bash",
    credentials = ["//auth:git"],
    tools       = ["//tools:git"],
    out         = "src",
    # A commit, not a branch or a tag, so the output is a function of the
    # def; `.git` is dropped because its bytes differ on every fetch.
    run         = "git init -q $OUT && "
                  + "git -C $OUT fetch -q --depth 1 https://github.com/acme/private-lib.git "
                  + "0123456789abcdef0123456789abcdef01234567 && "
                  + "git -C $OUT checkout -q FETCH_HEAD && rm -rf $OUT/.git",
)
```

The same credential works for submodules over HTTPS, and for a `bash` target that
runs `go mod download`. Give that target `//tools:git` beside its Go tool, and
set `GOPRIVATE` (for example `github.com/acme/*`) in its `env`. Then `go` fetches
those modules with git, which asks the helper, and not from the proxy.

The helper answers HTTPS only. A module or submodule with an address such as
`git@github.com:…` goes through ssh, which the helper does not cover.

The `go` plugin's own module fetch (`go.download`) is different. It uses the
host's `git` and your own credentials, not a heph credential (see
[Private modules](../GO_MODULES.md#private-modules)).

### GitHub Enterprise Server

With `hostname`, `cli_token` asks `gh` for that server's token. The git helper
takes the server's host. For a host that is not github.com, `gh` reads
`GH_ENTERPRISE_TOKEN`, not `GH_TOKEN`. So write out the presentation, and do not
use `heph.gh.present`:

```python
target(
    name    = "ghe",
    driver  = "auth.credential",
    sources = [heph.gh.cli_token(tools = "//tools:gh", hostname = "github.acme.com")],
    present = {
        "env":    {"GH_ENTERPRISE_TOKEN": "${token}"},
        "helper": {"presenter": "gh.git", "hosts": ["github.acme.com"]},
    },
)
# a consumer sets GH_HOST = "github.acme.com" in its own `env`
```

`heph auth login //auth:ghe` runs `gh auth login --hostname github.acme.com`.

A private release asset takes three settings:

- the source's server: `api_url` for an app, `hostname` for `cli_token`
- the netrc host
- the asset's `server_url`, from which heph derives its API URL

```python
target(
    name    = "ghe_api",
    driver  = "auth.credential",
    sources = [
        heph.gh.app_token(
            app_id          = "12",
            private_key_env = "GHE_APP_PRIVATE_KEY",
            owner           = "acme",
            permissions     = {"contents": "read"},
            api_url         = "https://github.acme.com/api/v3",
            when            = "ci",
        ),
        heph.gh.cli_token(tools = "//tools:gh", hostname = "github.acme.com"),
    ],
    present = heph.gh.netrc("github.acme.com"),
)

heph.gh.release_asset(
    name        = "tool",
    repo        = "acme/private-tool",
    tag         = "v1.0",
    asset       = "tool-linux-amd64",
    sha256      = "…",
    server_url  = "https://github.acme.com",
    credentials = [":ghe_api"],
)
```

Register the app on the server you use it with. An app from github.com does not
work on another server.

### Two hosts on one target

A target that fetches from github.com and from a GitHub Enterprise server
names both credentials. git reads one `GIT_CONFIG_COUNT`, so heph merges
every `gh.git` credential of the target into one indexed set, in host order.
Each host's helper asks for the credential that listed that host:

<!-- tested: crates/e2e/tests/credential.rs::two_git_credentials_for_two_hosts_share_one_git_config -->
```python
target(name = "dotcom", driver = "auth.credential",
       sources = [heph.gh.cli_token(tools = "//tools:gh")],
       present = heph.gh.git(["github.com"]))
target(name = "ghe", driver = "auth.credential",
       sources = [heph.gh.cli_token(tools = "//tools:gh", hostname = "github.acme.com")],
       present = heph.gh.git(["github.acme.com"]))

target(name = "fetch", driver = "bash", cache = False,
       credentials = ["//auth:dotcom", "//auth:ghe"],
       run = "git clone https://github.com/acme/a && git clone https://github.acme.com/acme/b")
```

heph refuses, at parse, a target with two credentials that list the same host.
The error names both. git asks one helper per host, and heph does not guess which
identity must answer. The comparison of hosts ignores case.

### A private release asset

`heph.gh.release_asset` with `credentials` fetches through the API. `http_fetch`
reads a netrc presentation for the API host, which is `api.github.com` and not
`github.com`. `heph.gh.netrc` writes one from the same chain. Its `hosts` is one
host or a list. Each entry is a host, not a URL:

<!-- tested: crates/e2e/tests/credential.rs::gh_app_token_fetches_a_private_release_asset; the equality with heph.auth.netrc, crates/e2e/tests/e2e/credential_vendor_keys.rs::gh_netrc_is_auth_netrc -->
```python
# //auth/BUILD
target(
    name    = "github_api",
    driver  = "auth.credential",
    sources = GITHUB,
    present = heph.gh.netrc(),   # api.github.com; heph.gh.netrc("github.acme.com") on GHES
)

# //tools/BUILD
heph.gh.release_asset(
    name        = "tool",
    repo        = "acme/private-tool",
    tag         = "v1.0",
    asset       = "tool-linux-amd64",
    sha256      = "…",
    executable  = True,
    credentials = ["//auth:github_api"],
)
```

The job token can read only its own repository's releases. For another
repository, see the note [above](#one-credential-gh-auth-token-on-a-laptop-github_token-on-actions).
[Private repositories](../GH_RELEASES.md#private-repositories) explains what the
function declares, how to cache the release JSON, and GitHub Enterprise.

### The Actions OIDC token as another cloud's identity

`heph.gh.actions_id_token(audience)` is the CI source of a cloud credential.
`heph.auth.oidc("gh.actions", audience = …)` calls it. It yields `id_token`, and
the cloud's presentation gives that token to the cloud's SDK as a subject token.
heph performs no exchange. For Google Cloud:

<!-- tested: oidc("gh.actions") is actions_id_token, crates/e2e/tests/credential.rs::oidc_github_actions_maps_to_the_gh_http_source -->
```python
# //auth/BUILD
PROVIDER = "projects/123456789/locations/global/workloadIdentityPools/github/providers/github"

target(
    name    = "gcp",
    driver  = "auth.credential",
    sources = [
        heph.gh.actions_id_token(
            audience = "https://iam.googleapis.com/" + PROVIDER,
            present  = heph.gcp.workload_identity(
                audience    = "//iam.googleapis.com/" + PROVIDER,
                impersonate = "deployer@acme-prod.iam.gserviceaccount.com",
            ),
        ),
        heph.gcp.access_token(tools = "//tools:gcloud", present = heph.gcp.token_env()),
    ],
)
```

The job needs the token permission. Without it, heph skips the OIDC source and
the chain goes on to the next source:

```yaml
permissions:
  id-token: write    # heph.gh.actions_id_token
  contents: read
```

The AWS form, with SSO on a laptop, is on the `aws` page:
[One credential: SSO on a laptop, OIDC on GitHub Actions](aws.md#one-credential-sso-on-a-laptop-oidc-on-github-actions).
Its presentation is [`heph.aws.web_identity`](aws.md#hephawsprocess-and-hephawsweb_identity).
For Google Cloud, see [`heph.gcp.workload_identity`](gcp.md#hephgcpworkload_identity).

### GitHub Container Registry

`job_token` and `cli_token` yield a bearer with no username. ghcr.io accepts the
bearer with any username. Give one with `heph.oci.docker`'s `username`
(`x-access-token` is GitHub's convention):

```python
# //auth/BUILD
target(
    name    = "ghcr",
    driver  = "auth.credential",
    sources = GITHUB,   # job_token on Actions, cli_token on a laptop (above)
    present = heph.oci.docker(["ghcr.io"], username = "x-access-token"),
)
```

```yaml
permissions:
  contents: read
  packages: write
env:
  GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
```

The default scopes of `gh auth login` do not include packages. To add them to an
existing login, run `gh auth refresh --scopes write:packages`. The registry
drivers and CLIs that read this are on [the `oci` page](oci.md#recipes).

## Troubleshooting

- `heph auth status` says which credentials apply here. `heph tool plugin list`
  shows whether `gh` loaded.
- `heph auth explain //auth:github` prints the whole chain:
  - each source, and why heph skipped it, with the fix on the next line
  - which source applies, and what it yields
  - one `presented by gh.git, which accepts basic, bearer` line per presenter
- `explain` labels the sources as follows:
  - `env(GITHUB_TOKEN)` is `job_token`.
  - `exec(gh from //tools:gh)` is `cli_token`.
  - `http($ACTIONS_ID_TOKEN_REQUEST_URL&audience=…)` is `actions_id_token`, and
    also `oidc("gh.actions")`, which calls it.
- Why heph skipped a source, as `explain` prints it:
  - `` not running in gh.actions: `GITHUB_ACTIONS` is not "true" ``: a
    `when = "ci:gh.actions"` source outside Actions. `GITHUB_ACTIONS unset`
    is the same for the default `when = "env:GITHUB_ACTIONS"`.
  - `GITHUB_TOKEN unset`, on Actions: the workflow does not export it. Add
    `GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}` to the job's or step's `env:`.
  - `ACTIONS_ID_TOKEN_REQUEST_TOKEN, ACTIONS_ID_TOKEN_REQUEST_URL unset`, on
    Actions, with the hint ``add `permissions: { id-token: write }` to the
    job``: GitHub gives the OIDC endpoint only to a job with that permission.
    The chain goes on to the next source, which on a runner usually fails too.
- The plugin is not configured:

  ```
  auth/BUILD:…: heph.gh.cli_token: no plugin named "gh"; plugins with functions: auth, fs, http_fetch, relocate.
  A plugin's functions exist once the workspace configures it: add its entry to `plugins:` in
  `.hephconfig`. See `heph inspect functions`
  ```

  Without the plugin, heph also refuses a `when = "ci:gh.actions"` or a
  `heph.auth.oidc("gh.actions")`, on a laptop as in CI:

  ```
  `when = "ci:gh.actions"`: no registered CI detector `gh.actions` (registered: none);
  a plugin registers one, and `heph tool plugin list` lists the configured plugins
  ```
  ```
  heph.auth.oidc("gh.actions"): `gh.actions` would be the `gh` plugin's, and this workspace
  configures no plugin `gh` with identity-token providers: add its entry (`path:` or `url:` of
  its manifest) to `plugins:` in `.hephconfig`. The providers are auth.generic;
  `heph tool plugin list` lists the configured plugins
  ```
  <!-- tested: crates/e2e/tests/credential.rs::{ci_gh_actions_without_the_gh_plugin_is_refused_at_parse, a_github_actions_oidc_without_the_gh_plugin_is_refused_naming_it} -->

- `credential //auth:github needs a sign-in (exec(gh from //tools:gh))`:
  `gh` holds no login for the host. Run `heph auth login //auth:github`.
- `` credential //auth:gh: source 1 (env(GITHUB_TOKEN)) yields no single kind (fields: github_token), but `gh.git` needs `password` (spelled token or password or value); it accepts basic, bearer ``:
  without a `kind`, `heph.auth.env(["GITHUB_TOKEN"])` yields a field with the
  name of the variable. Use `heph.gh.job_token()`, or add `kind = "bearer"`.
  <!-- tested: crates/e2e/tests/e2e/credential_kinds.rs::a_kind_refusal_names_what_was_yielded_and_what_is_accepted -->
- ``heph.gh.git: `hosts` must not be empty``, or for `heph.gh.present(hosts =
  [])`, ``the git credential helper needs at least one entry in `hosts` — a
  credential config with no host matches no fetch``: name every host that git
  fetches from.
  <!-- tested: crates/plugin-gh/src/credential.rs::function_tests::git_is_the_git_helper_for_its_hosts -->
- git fails with its own `could not read Username for 'https://<host>'`. There
  are two possible causes. The host is not in `hosts`, so git does not know about
  the helper. Or the `git` tool is older than 2.31 and ignores
  `GIT_CONFIG_COUNT`. Hosts match exactly, except for case: `github.com` does not
  cover `ghe.github.com` or `github.com:8443`. The helper answers only `https`.
  For a host it does not cover, the helper fails on stderr with ``the request for "https://gitlab.com"
  matches none of the declared github.com``.
  <!-- tested: crates/plugin-gh/src/credential_tests.rs::an_unmatched_helper_request_fails_naming_the_declared_ones -->
- `heph.gh.app_token` (labelled `gh.app_token`):
  <!-- tested: crates/plugin-gh/src/app_token/tests.rs -->
  - `GH_APP_PRIVATE_KEY unset`: the variable that `private_key_env` names is
    unset or empty here. On Actions, export the secret in the job's `env:`.
  - `` `GH_APP_PRIVATE_KEY` holds no PEM private key ``: the value is not the
    file GitHub gave you, or it lost its line breaks. With `does not decode as an
    RSA key`, the end of the PEM is missing.
  - `answered 401 Unauthorized: GitHub did not accept the app's signature`:
    the key belongs to another app or was deleted, `app_id` is wrong, or this
    machine's clock is wrong by minutes.
  - `` GitHub App `123456` is not installed on `acme` ``: install it from the
    app's settings page, or check `owner`.
  - `` does not grant `contents: write` (it grants `read`) ``: add the
    permission to the app, then ask the owner to accept the change. Until the
    owner accepts, the installation keeps its old permissions.
  - ``has no access to at least one of the `repositories` ``: a name is
    misspelled, or the installation is limited to selected repositories that do
    not include this one. GitHub does not say which.
- `remote: Repository not found` or a 403 from git or `gh` on Actions: the job
  token cannot see another repository, or the job's `permissions` do not
  allow what the command does. See
  [the first recipe](#one-credential-gh-auth-token-on-a-laptop-github_token-on-actions).
