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
  - url: https://…/heph-gh-plugin.json   # or `path:` to a local manifest
```

Without it, a BUILD file calling `heph.gh.*` is refused at evaluation, a
`ci:github_actions` or `oidc("github_actions")` naming no registered detector
or provider is refused (see [The chain](../CREDENTIALS.md#the-chain) and
[Vendor functions](../CREDENTIALS.md#vendor-functions)), and a consumer of a
credential presenting through `gh.git` is refused before anything is acquired
(see [What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins)).

The `gh` CLI, for `heph.gh.cli_token`, comes from a tool target you declare
(`tool`), never from the host.

<!-- TODO(D2): a worked `//tools:gh` tool target, and the laptop + CI chain in
full. -->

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
function with the same arguments. The mapping moved the `github_actions`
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

<!-- TODO(D2): `gh auth token` on a laptop + `GITHUB_TOKEN` on Actions, one
credential; git over HTTPS with `heph.gh.git` (private Go modules, submodules);
a private release asset (docs/GH_RELEASES.md); the Actions OIDC token as the
CI half of an AWS or GCP credential. Name the test beside each snippet. -->

## Troubleshooting

<!-- TODO(D2): `heph auth explain`, `heph tool plugins`, and the common
errors verbatim (missing plugin entry, `ci:github_actions` with no registered
detector, a missing `id-token: write` permission). -->
