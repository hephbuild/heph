# The `oci` plugin

The `oci` plugin builds, pulls and pushes container images. For credentials it
provides the `oci.docker` presenter (the Docker credential helper protocol,
through a generated `DOCKER_CONFIG`) and the BUILD function `heph.oci.docker`,
and its registry drivers (`oci.pull`, `oci.push`, `oci.exists`, `oci.tag`) read
that presentation to authenticate. The credential model is in
[docs/CREDENTIALS.md](../CREDENTIALS.md).

## Setup

The plugin ships as the `heph-oci-plugin` cdylib, which carries `oci.docker`
beside its drivers. A workspace that uses its drivers, calls
`heph.oci.docker`, or presents through a `helper` naming `"oci.docker"`, adds
its manifest to `plugins:` in `.hephconfig`:

```yaml
plugins:
  - url: https://…/heph-oci-plugin.json   # or `path:` to a local manifest
```

Without it, a consumer of a credential presenting through `oci.docker` is
refused before anything is acquired, naming the plugin (see
[What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins)):

```
credential //auth:ghcr presents through `oci.docker`, the `oci` plugin's presenter, and this
workspace does not configure the `oci` plugin: add its entry (`path:` or `url:` of its
manifest) to `plugins:` in `.hephconfig`
```

<!-- TODO(D2): a worked `//tools:docker` tool target for targets that run the
docker CLI themselves. -->

## Credentials

### `heph.oci.docker` and the `oci.docker` presenter

**`heph.oci.docker(registries, username = None)`** is a presentation: it
presents the credential to every Docker-helper client (the docker CLI, and
this plugin's registry drivers) for the registries listed.

| Presenter | How it is presented | Wire shape |
|---|---|---|
| `oci.docker` | a generated `DOCKER_CONFIG` directory pointing per-registry at a `docker-credential-heph` shim | the bare registry URL on stdin; `{"ServerURL","Username","Secret"}` on stdout, `Username` = the material's own, else `username` |

`username` is the name a token-only credential is answered under. A registry
takes a bearer token as the password of basic auth, under a username of its
own convention, which no token source knows: `oauth2accesstoken` for
Artifact Registry, `AWS` for ECR, any name for ghcr.io (`x-access-token`).
The material's own `username` wins, since it is the identity's; `username`
stands in for one the material lacks. **Without `username`, the presentation
accepts only `basic` material** (a `username` and a password or token), so a
token-only (`bearer`) source is refused at parse by the kind check, and the
refusal ends with what to set. A source whose yield is known only at acquire
is refused there, before anything is presented. The docker CLI's `<token>`
marker (an OAuth refresh token to exchange) is never answered implicitly; ask
for it with `username = "<token>"`.

`oci.docker` is the only presentation that touches `PATH`, because Docker
resolves a helper by executable name — its shim directory comes right after
the target's own tools, so a declared tool of the same name wins. It owns the
name `docker` in a presentation directory. Docker's `store` and `erase` reach
it like any request, and it answers them with nothing and changes nothing,
since the material is the chain's, not the tool's. Before presenters were
named, this was the `"docker"` dialect; a helper now names `"oci.docker"`.

Amazon ECR's password comes from [`heph.aws.ecr_login`](aws.md#hephawsecr_login),
presented with `heph.oci.docker`.

### Registry drivers: `oci.pull`, `oci.push`, `oci.exists` and `oci.tag`

These speak the registry protocol in-process rather than spawning a tool, so
they cannot simply inherit a presented environment. Instead they read the one
presentation a registry client already understands, the Docker helper:

```python
ghcr = target(
    name    = "ghcr",
    driver  = "auth.credential",
    # An `env` source names each field after its variable, lowercased: this
    # yields `username` and `password`, which the docker helper answers with.
    sources = [heph.auth.env(["USERNAME", "PASSWORD"])],
    present = heph.oci.docker(["ghcr.io"]),
)

target(name = "base", driver = "oci.pull", ref = "ghcr.io/acme/base@sha256:…", credentials = [ghcr])
target(name = "push", driver = "oci.push", image = ":img", ref = "ghcr.io/acme/app:1.2", credentials = [ghcr])
# Fails unless the reference resolves; writes `exists.ref`, pinned by digest.
target(name = "exists", driver = "oci.exists", ref = "${read://app:push}", credentials = [ghcr])
# Points more tags, in the same repository, at the image `ref` names.
target(name = "release", driver = "oci.tag", ref = "${read://app:push}", tags = ["latest"], credentials = [ghcr])
```

`oci.exists` and `oci.tag` act on the registry as it is when they run, so
neither is cached: both run every time they are requested, and `oci.exists` is
a check, not a cache gate. Each writes `<name>.ref` as the pinned
`registry/repository@digest`, where `oci.push` writes the `registry/repository:tag`
it pushed to.

`oci.exists` counts an image as missing only when the registry says it is
unknown (a 404, `MANIFEST_UNKNOWN` or `NAME_UNKNOWN`), and its error quotes the
registry's answer. A 401 or a 403 is an error of its own. The token exchange
runs before any manifest request, so a credential the registry's token endpoint
refuses is an error that names the registry, not an anonymous request that
comes back as "missing". A registry that challenges with Basic has no exchange:
it checks the credential on the manifest request, which then fails with a 401,
also an error. One case no client can tell apart: a registry that hides private
repositories behind a 404 answers an identity that may not read the image
exactly as it answers for an image that is not there.

`oci.tag` needs push access. It pushes the manifest's own bytes back under each
tag, so every tag resolves to the digest `ref` did, and a multi-platform list
is retagged whole. A tag that already exists is moved, silently; one that
already points at the image is checked with a `HEAD` and not written, so a
re-run costs the registry reads, not writes. The tags are not moved atomically:
each is its own request, so a failure partway leaves the earlier ones moved.
The error names them, and a re-run moves the rest.

`oci.push` and `oci.tag` retry a request the registry turns away for now
(HTTP 429 or an envelope coded `TOOMANYREQUESTS`; 502, 503 or 504) up to six
times, with jittered waits growing from 0.5s to 8s; a 500 is not retried. A
retried blob upload starts over. A registry that meters writes tightly (ECR
allows about 10 manifest writes a second per account and region, and every
push and tag writes at least one) can still turn a large batch of them away.
Cap how many run at once with a custom pool, on the push targets and the tag
targets alike:

```yaml
# .hephconfig
resources:
  registry_write: 4
```

```python
target(name = "push", driver = "oci.push", image = ":image", ref = "registry.io/me/app:${image_hashout}",
       resources = {"registry_write": 1})
target(name = "release", driver = "oci.tag", ref = "${read://app:push}", tags = ["latest"],
       resources = {"registry_write": 1})
```

The driver reads `credHelpers` from the mount's `DOCKER_CONFIG` and calls the
`docker-credential-heph` shim the same way the docker CLI would. The pinned
source and the refresh rules therefore apply exactly as they do for any other
consumer.

The answer is sent as basic auth, which is how a registry takes a token: as the
password, under a username the registry chooses. ghcr.io and GitLab accept any
name, Google Artifact Registry wants `oauth2accesstoken`, ECR wants `AWS`, and
Docker Hub wants your account name: `username` on `heph.oci.docker` supplies
it for a token-only source (above). The driver refuses an answer whose
`Username` is the docker CLI's `<token>` marker, which means an OAuth refresh
token to exchange: sent as-is, it would be a raw bearer token that skips the
registry's token exchange, which registries reject for a personal access
token.

The declared path always authenticates with basic auth. `ambient_credentials`
turns a Docker `identitytoken` into a bearer token, as the ambient lookup always
has.

**Three modes, chosen in the BUILD file:**

| The target sets | It authenticates as |
|---|---|
| nothing (the default) | anonymous |
| `credentials = [...]` | those credentials only |
| `ambient_credentials = True` | the host's own Docker config (`~/.docker/config.json`, its `credsStore`/`credHelpers`, podman's `auth.json`), and anonymous for a registry it has nothing for |

The default is anonymous, not the host's login. An identity nobody declared is
not one heph should pick up by itself, and the same BUILD file would otherwise
make different requests on a laptop and on a runner. `ambient_credentials` is
the opt-in for a developer who wants their own `docker login`. It is visible in
the BUILD file, where a reviewer sees it. A failed anonymous request says it was
anonymous, and names both attributes.

The two attributes are exclusive, and setting both is refused at parse. With
`credentials`, a registry none of them covers is an error that names the
registry. Two credentials covering one registry are also refused. Falling back
would let a typo in a declaration run the request as someone else.

The registry must be listed in `heph.oci.docker([...])`. Scheme, path and the
Docker Hub aliases (`docker.io`, `index.docker.io`, `registry-1.docker.io`) are
normalized, so `["docker.io"]` covers `alpine`. A credential presented as plain
`env` is not consulted, and the error names it.

`oci.pull` is cacheable, so the rule under
[Two more places the naive reading breaks](../CREDENTIALS.md#two-more-places-the-naive-reading-breaks)
applies directly. Its default is cache on for both tiers, so an
unpinned credential-gated pull meets all three conditions of the residual risk
on its own. The tag resolves against the caller's identity, and a registry that
filters a tag by permission, such as an Artifactory or Nexus virtual repository,
can serve one identity's image to another through the shared remote. The driver
warns at parse. Pin by `@sha256:`, or set `cache = False`.

A digest-pinned gated pull is remote-cached like any other. Anyone who can read
the remote cache can read the image, so pinning restores reproducibility, not
access control.

`oci.docker_build` does not take `credentials` yet. Its `docker buildx` reads
`DOCKER_CONFIG` for more than auth: contexts, builder instances, and on Docker
Desktop the `cli-plugins` directory that buildx itself lives in. Pointing it at
a generated directory would break the build rather than authenticate it. A
private base image goes through `oci.pull(layout = True, credentials = [...])`
and `bases`, which is also the hermetic way to take one.

## Recipes

<!-- TODO(D2): ghcr.io with `GITHUB_TOKEN` on Actions and `gh auth token` on a
laptop; ECR push with `heph.aws.ecr_login`; Artifact Registry with
`heph.gcp.access_token` (username `oauth2accesstoken`); docker credHelpers for
a target that runs the docker CLI. Name the test beside each snippet. -->

## Troubleshooting

<!-- TODO(D2): `heph auth explain`, `heph tool plugins`, and the common
errors verbatim (missing plugin entry, a registry no credential covers,
material with no `username`, an anonymous request). -->
