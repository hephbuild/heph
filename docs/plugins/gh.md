# The `gh` plugin

The `gh` plugin carries what heph knows about GitHub. For credentials: the
`gh.git` presenter (git's credential helper), the sources `heph.gh.cli_token`,
`heph.gh.job_token` and `heph.gh.actions_id_token`, the presentations
`heph.gh.present` and `heph.gh.git`, the `github_actions` CI detector (for
`when = "ci:github_actions"`) and the `github_actions` identity-token provider
(for `heph.auth.oidc("github_actions")`). It also ships release-asset fetching
([docs/GH_RELEASES.md](../GH_RELEASES.md)) and Actions reporting
([docs/GHA_REPORTING.md](../GHA_REPORTING.md)). The credential model is in
[docs/CREDENTIALS.md](../CREDENTIALS.md).

## Setup

The plugin ships as its own cdylib, `heph-gh-plugin`. A workspace that calls
`heph.gh.*`, writes `heph.auth.oidc("github_actions")` or `when =
"ci:github_actions"`, or presents through a `helper` naming `"gh.git"`, adds its
manifest to `plugins:` in `.hephconfig`:

```yaml
plugins:
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/heph-gh-plugin.json
    checksum: sha256:…   # pins the manifest; the manifest pins the cdylib
```

It is not built into heph. `<version>` is a heph release, and the
`checksum` is the content of the `heph-gh-plugin.json.sha256` asset that
release publishes beside the manifest. A local build is named with `path:` to
its manifest instead of `url:`.

`heph tool plugins` lists it once it loads, with its functions
(`heph.gh.cli_token`, …), and `heph inspect functions` prints each one's
documentation.

Without it, a BUILD file calling `heph.gh.*` is refused at evaluation, a
`ci:github_actions` or `oidc("github_actions")` naming no registered detector
or provider is refused (see [The chain](../CREDENTIALS.md#the-chain) and
[Vendor functions](../CREDENTIALS.md#vendor-functions)), and a consumer of a
credential presenting through `gh.git` is refused before anything is acquired
(see [What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins)).

The `gh` CLI, for `heph.gh.cli_token`, comes from a tool target you declare
(`tools`), never from the host. So does `git`, for a target that clones: a
target's `PATH` holds its own tools and heph's builtins, not the host's
directories.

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

- **GitHub's own release**, one asset per platform, through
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

- **The CLI already on heph's `PATH`** (a devenv shell, Homebrew):
  `tools = "//@heph/bin:gh"`, heph's host-binary target, and
  `//@heph/bin:git` likewise. Nothing is pinned: each machine runs the
  version it has.

## What the target sees

| Presentation | Environment | Files |
|---|---|---|
| `heph.gh.present(hosts)` | `GH_TOKEN` (the token), plus the `git` helper's variables below | none |
| `heph.gh.git(hosts)` | `GIT_CONFIG_COUNT` (one per host, across every `gh.git` credential of the target), `GIT_CONFIG_KEY_<n>` = `credential.https://<host>.helper`, `GIT_CONFIG_VALUE_<n>` = `!<heph> __auth-helper gh.git --socket … --token …` | none |
| `heph.auth.netrc(["api.github.com"], login = "x-access-token")` | `NETRC` | a `0600` netrc, gone with the sandbox |

No gitconfig is written, and the developer's own is never read or touched:
git (2.31 or later) reads the `GIT_CONFIG_*` variables as configuration, so
the helper exists only for the target's processes. When git needs a
password for one of `hosts` over HTTPS, it runs that `heph __auth-helper
gh.git` command. The helper is a thin client: it forwards git's request to
the heph process running the target, which answers with `username`
(`x-access-token` unless the material has a `username`), `password` (the
token) and, when the material expires, `password_expiry_utc`, so git asks
again after it passes. The callback works only while the target runs (see
[The callback asks the run, not the chain](../CREDENTIALS.md#the-callback-asks-the-run-not-the-chain)).

`GH_TOKEN` is the `gh` CLI's own variable and wins over any stored login.
It is set from the material the run started with.

## Credentials

### Functions

GitHub's functions each return the same dict as the `heph.auth.*` source it
stands for:

| Function | Expands to | Yields | Applies |
|---|---|---|---|
| `heph.gh.cli_token(tools, bin = "gh", hostname = None)` | `heph.auth.exec([bin, "auth", "token"], tools = tools)` (one address or a list, in order), `login` `gh auth login`; `--hostname` on both when given | `bearer`, no expiry: never written to disk | wherever `bin` runs |
| `heph.gh.job_token()` | `heph.auth.env(["GITHUB_TOKEN"], kind = "bearer")` | `bearer` | `when = "env:GITHUB_ACTIONS"` |
| `heph.gh.actions_id_token(audience = None)` | `heph.auth.http("$ACTIONS_ID_TOKEN_REQUEST_URL&audience=<audience, percent-encoded>", headers = {"Authorization": "Bearer $ACTIONS_ID_TOKEN_REQUEST_TOKEN"}, fields = {"id_token": "value"}, expires = {"jwt_exp": "value"})` | `id_token`, read from the job's environment: never written to disk. It expires at the JWT's `exp` | `when = "env:GITHUB_ACTIONS"`; the hint names `permissions: { id-token: write }` |
| `heph.gh.present(hosts = "github.com")` | a presentation: `GH_TOKEN` and the `git` helper | — | — |
| `heph.gh.git(hosts)` | a presentation: the `git` helper for `hosts` | — | — |

`heph.gh.present` replaced `heph.auth.github` and returns the presentation it
returned, so a key made with the old spelling is the key the new one makes.

`heph.gh.actions_id_token` is the `http` source's
[`expires = {"jwt_exp": …}`](../CREDENTIALS.md#http-and-socket-one-request-whose-response-is-the-credential):
the token's `exp` claim, parsed and never verified, says when to mint again.
The source reads the job's environment, so the job needs `permissions: {
id-token: write }`; the other cloud plugins take its token as a subject token
([`heph.aws.web_identity`](aws.md#hephawsprocess-and-hephawsweb_identity),
[`heph.gcp.workload_identity`](gcp.md#hephgcpworkload_identity)).

### The `github_actions` CI detector

The plugin registers the CI detector `github_actions`: `GITHUB_ACTIONS=true`.
`when = "ci:github_actions"` asks only it, and plain `when = "ci"` holds when it
matches (see `when` under [The chain](../CREDENTIALS.md#the-chain)).

### The `github_actions` identity-token provider

The plugin declares the identity-token provider `github_actions` as
`heph.gh.actions_id_token`, so `heph.auth.oidc("github_actions", …)` calls that
function with the same arguments. It is available when both
`ACTIONS_ID_TOKEN_REQUEST_URL` and `ACTIONS_ID_TOKEN_REQUEST_TOKEN` are set,
which is what lets a bare `heph.auth.oidc(audience = …)` pick it on a runner
(see [A bare `heph.auth.oidc` on Actions](#a-bare-hephauthoidc-on-actions)).
Its declaration (`IdTokenProvider`, see [Vendor functions](../CREDENTIALS.md#vendor-functions)):

```json
{"name": "github_actions", "function": "actions_id_token",
 "available": [{"env": ["ACTIONS_ID_TOKEN_REQUEST_URL", "ACTIONS_ID_TOKEN_REQUEST_TOKEN"]}]}
```

The mapping moved the `github_actions`
source's resolution key once: it is the `http` request's now. The token was
minted from the job's environment and never stored, so nothing re-acquires
that was not already minted every run.

### The `gh.git` presenter

| Presenter | How it is presented | Wire shape |
|---|---|---|
| `gh.git` | `GIT_CONFIG_COUNT` + `GIT_CONFIG_KEY_n`/`GIT_CONFIG_VALUE_n`, so no gitconfig is written and the developer's own is never touched | `key=value` lines terminated by a blank line, including `password_expiry_utc` |

`gh.git` deliberately writes no file. It owns the `GIT_CONFIG_` environment
prefix: no other presenter may produce a name under it. git's `store` and
`erase` reach it like any request, and it answers them with nothing and
changes nothing, since the material is the chain's, not the tool's. Before
presenters were named, this was the `"git"` dialect; a helper now names
`"gh.git"`.

## Recipes

### One credential: `gh auth token` on a laptop, `GITHUB_TOKEN` on Actions

<!-- tested (the pieces, not this chain): crates/plugin-gh/src/credential.rs::function_tests::{job_token_is_a_bearer_over_github_token_inside_actions, cli_token_runs_gh_auth_token_from_the_tool, present_is_gh_token_plus_the_git_helper}; crates/e2e/tests/credential.rs::{gh_cli_token_has_no_expiry_and_stays_off_disk, ci_github_actions_asks_the_gh_plugins_detector} -->
```python
# //auth/BUILD
GITHUB = [
    # GitHub Actions: the job's token. The workflow exports it (below).
    heph.gh.job_token(when = "ci:github_actions"),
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
applies under `env:GITHUB_ACTIONS` by default; `when = "ci:github_actions"`
asks the plugin's detector instead (`GITHUB_ACTIONS=true`), and either works.

Signing in on a laptop:

```sh
heph auth status                   # one row per credential; non-zero unless all are ok
heph auth login //auth:github      # runs `gh auth login` from //tools:gh
```

A build never signs in. `gh auth token` reports no expiry, so the token is
asked for on every run and never written to disk.

On Actions, `GITHUB_TOKEN` is not in a step's environment unless the
workflow puts it there, and its `permissions` bound what it may do:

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
private repository, store a token that can read it (a fine-grained personal
access token, or a GitHub App's) as a secret, export it under another name,
and put a source for it first: `heph.auth.env(["ORG_TOKEN"], kind = "bearer",
when = "ci:github_actions")`.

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

The same credential serves submodules over HTTPS and a `bash` target that
runs `go mod download`: give it `//tools:git` beside its Go tool, and set
`GOPRIVATE` (for example `github.com/acme/*`) in its `env`, so `go` fetches
those modules with git, which asks the helper, instead of from the proxy.
The helper answers HTTPS only: a module or submodule addressed as
`git@github.com:…` goes through ssh, which this does not cover.

The `go` plugin's own module fetch (`go.download`) is different: it uses the
host's `git` and your own credentials, not a heph credential (see
[Private modules](../GO_MODULES.md#private-modules)).

### GitHub Enterprise Server

`cli_token`'s `hostname` asks `gh` for that server's token, and the git
helper takes the server's host. `gh` reads `GH_ENTERPRISE_TOKEN`, not
`GH_TOKEN`, for a host that is not github.com, so write the presentation out
rather than use `heph.gh.present`:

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

### Two hosts on one target

A target that fetches from github.com and from a GitHub Enterprise server
names both credentials. git reads one `GIT_CONFIG_COUNT`, so heph merges
every `gh.git` credential of the target into one indexed set, in host order,
and each host's helper calls back for the credential that listed it:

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

One host listed by two credentials of one target is refused at parse, naming
both: git asks one helper per host, and which identity answers is not the
target's to guess. Hosts compare case-insensitively.

### A private release asset

`heph.gh.release_asset` with `credentials` fetches through the API, and
`http_fetch` reads a netrc presentation for the API host. The same chain
yields the token; netrc needs a login, which GitHub ignores:

<!-- tested: the fetch through a netrc credential, crates/e2e/tests/e2e/gh_release_asset.rs::release_asset_with_credentials_fetches_a_private_asset -->
```python
# //auth/BUILD
target(
    name    = "github_api",
    driver  = "auth.credential",
    sources = GITHUB,
    present = heph.auth.netrc(["api.github.com"], login = "x-access-token"),  # password: ${token}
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

The job token can read only its own repository's releases; see the note on
another repository [above](#one-credential-gh-auth-token-on-a-laptop-github_token-on-actions).
[Private repositories](../GH_RELEASES.md#private-repositories) covers what the
function declares, caching the release JSON, and GitHub Enterprise.

### The Actions OIDC token as another cloud's identity

`heph.gh.actions_id_token(audience)`, or `heph.auth.oidc("github_actions",
audience = …)` which calls it, is the CI half of a cloud credential: it
yields `id_token`, and the cloud's presentation hands it to that cloud's SDK
as a subject token. heph performs no exchange. For Google Cloud:

<!-- tested: oidc("github_actions") is actions_id_token, crates/e2e/tests/credential.rs::oidc_github_actions_maps_to_the_gh_http_source -->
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

The job needs the token permission; without it the OIDC source is skipped and
the chain falls to the next source:

```yaml
permissions:
  id-token: write    # heph.gh.actions_id_token
  contents: read
```

The AWS form, with an SSO laptop half, is on the `aws` page:
[One credential: SSO on a laptop, OIDC on GitHub Actions](aws.md#one-credential-sso-on-a-laptop-oidc-on-github-actions),
presented through [`heph.aws.web_identity`](aws.md#hephawsprocess-and-hephawsweb_identity).
For Google Cloud, see [`heph.gcp.workload_identity`](gcp.md#hephgcpworkload_identity).

### A bare `heph.auth.oidc` on Actions

`heph.auth.oidc(audience = …)` names no provider and picks, when the credential
is fetched, the one identity-token provider available on the host (see
[Vendor functions](../CREDENTIALS.md#vendor-functions)). On a GitHub runner
whose job may mint a token, that is `github_actions`:

<!-- tested: crates/e2e/tests/credential.rs::a_bare_oidc_uses_the_one_available_provider -->
```python
# //auth/BUILD
target(
    name    = "aws",
    driver  = "auth.credential",
    sources = [
        heph.auth.oidc(
            audience = "sts.amazonaws.com",
            present  = heph.aws.web_identity(role = "arn:aws:iam::111111111111:role/ci-deploy"),
        ),
    ],
)
```

```yaml
# .github/workflows/deploy.yml
permissions:
  id-token: write    # sets ACTIONS_ID_TOKEN_REQUEST_URL and _TOKEN for the job
  contents: read
```

Without `id-token: write` the runner sets neither variable, so no provider is
available and the source is skipped, listing what each provider needs. If the
job also sets `HEPH_OIDC_TOKEN` (or `HEPH_OIDC_TOKEN_FILE`), `generic` is
available too, and heph refuses to pick:

<!-- tested: crates/e2e/tests/credential.rs::a_bare_oidc_with_several_providers_available_is_refused_naming_them -->
```
several identity-token providers are available here (`generic`, `github_actions`), so heph
will not pick one: name one, as in `heph.auth.oidc("generic", …)`, or `"github_actions"` in
its place
```

The walk stops at that source instead of falling through to the next. Name the
provider, which skips detection:

```python
heph.auth.oidc(
    "github_actions",
    audience = "sts.amazonaws.com",
    present  = heph.aws.web_identity(role = "arn:aws:iam::111111111111:role/ci-deploy"),
)
```

### GitHub Container Registry

`job_token` and `cli_token` yield a bearer with no username, and the `oci`
drivers refuse material without one, so ghcr.io takes its own sources: on
Actions the workflow's `USERNAME` and `PASSWORD`, on a laptop `gh auth
token` as the password under a literal username (ghcr.io accepts any):

```python
# //auth/BUILD
target(
    name    = "ghcr",
    driver  = "auth.credential",
    sources = [
        heph.auth.env(["USERNAME", "PASSWORD"], when = "ci:github_actions"),
        heph.auth.exec(["gh", "auth", "token"], kind = "basic",
                       fields = {"username": heph.auth.literal("x-access-token")},
                       login  = [["gh", "auth", "login", "--scopes", "write:packages"]],
                       tools  = ["//tools:gh"]),
    ],
    present = heph.oci.docker(["ghcr.io"]),
)
```

```yaml
permissions:
  contents: read
  packages: write
env:
  USERNAME: ${{ github.actor }}
  PASSWORD: ${{ secrets.GITHUB_TOKEN }}
```

`gh auth login`'s default scopes do not include packages; an existing login
adds them with `gh auth refresh --scopes write:packages`. The registry drivers
and CLIs that read this are on [the `oci` page](oci.md#recipes).

## Troubleshooting

- `heph auth status` says which credentials apply here; `heph auth explain
  //auth:github` prints the whole chain: each source, why it was skipped (with
  the fix on the next line), which applies, what it yields, and one
  `presented by gh.git, which accepts basic, bearer` line per presenter.
  `heph tool plugins` shows whether `gh` loaded. The sources are labelled
  `env(GITHUB_TOKEN)` (`job_token`), `exec(gh from //tools:gh)`
  (`cli_token`) and `http($ACTIONS_ID_TOKEN_REQUEST_URL&audience=…)`
  (`actions_id_token`, and `oidc("github_actions")`, which is it).
- Why a source was skipped, as `explain` prints it:
  - `` not running in github_actions: `GITHUB_ACTIONS` is not "true" ``: a
    `when = "ci:github_actions"` source off Actions. `GITHUB_ACTIONS unset`
    is the same for the default `when = "env:GITHUB_ACTIONS"`.
  - `GITHUB_TOKEN unset`, on Actions: the workflow does not export it. Add
    `GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}` to the job's or step's `env:`.
  - `ACTIONS_ID_TOKEN_REQUEST_TOKEN, ACTIONS_ID_TOKEN_REQUEST_URL unset`, on
    Actions, with the hint ``add `permissions: { id-token: write }` to the
    job``: GitHub hands the OIDC endpoint only to a job with that permission.
    The chain falls to the next source, which on a runner usually fails in turn.
- The plugin is not configured:

  ```
  auth/BUILD:…: heph.gh.cli_token: no plugin named "gh"; plugins with functions: auth, fs.
  A plugin's functions exist once the workspace configures it: add its entry to `plugins:` in
  `.hephconfig`. See `heph inspect functions`
  ```

  A `when = "ci:github_actions"` or `heph.auth.oidc("github_actions")`
  without it is refused too, on a laptop as in CI:

  ```
  `when = "ci:github_actions"`: no registered CI detector `github_actions` (registered: none);
  a plugin registers one, and `heph tool plugins` lists the configured plugins
  ```
  ```
  heph.auth.oidc("github_actions"): no configured plugin provides the identity-token provider
  "github_actions"; the providers are generic. A plugin declares its own; `heph tool plugins`
  lists the configured plugins
  ```
  <!-- tested: crates/e2e/tests/credential.rs::{ci_github_actions_without_the_gh_plugin_is_refused_at_parse, a_github_actions_oidc_without_the_gh_plugin_is_refused_naming_it} -->

- `credential //auth:github needs a sign-in (exec(gh from //tools:gh))`:
  `gh` holds no login for the host. Run `heph auth login //auth:github`.
- `` credential //auth:gh: source 1 (env(GITHUB_TOKEN)) yields no single kind (fields: github_token), but `gh.git` needs `password` (spelled token or password or value); it accepts basic, bearer ``:
  a bare `heph.auth.env(["GITHUB_TOKEN"])` yields a field named after the
  variable. Use `heph.gh.job_token()`, or add `kind = "bearer"`.
  <!-- tested: crates/e2e/tests/e2e/credential_kinds.rs::a_kind_refusal_names_what_was_yielded_and_what_is_accepted -->
- ``heph.gh.git: `hosts` must not be empty``, or for `heph.gh.present(hosts =
  [])`, ``the git credential helper needs at least one entry in `hosts` — a
  credential config with no host matches no fetch``: name every host git
  fetches from.
  <!-- tested: crates/plugin-gh/src/credential.rs::function_tests::git_is_the_git_helper_for_its_hosts -->
- git fails with its own `could not read Username for 'https://<host>'`: the
  host is not in `hosts`, so git was never told about the helper, or the `git`
  tool predates 2.31 and ignores `GIT_CONFIG_COUNT`. Hosts match
  exactly, ignoring case: `github.com` does not cover `ghe.github.com` or
  `github.com:8443`, and only `https` is answered. A helper asked about a host
  it does not cover fails on stderr with ``the request for "https://gitlab.com"
  matches none of the declared github.com``.
  <!-- tested: crates/plugin-gh/src/credential_tests.rs::an_unmatched_helper_request_fails_naming_the_declared_ones -->
- `remote: Repository not found` or a 403 from git or `gh` on Actions: the job
  token cannot see another repository, or the job's `permissions` do not
  grant what the command does. See
  [the first recipe](#one-credential-gh-auth-token-on-a-laptop-github_token-on-actions).
