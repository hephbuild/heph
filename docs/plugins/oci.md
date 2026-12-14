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
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/heph-oci-plugin.json
    checksum: sha256:…   # pins the manifest; the manifest pins the cdylib
```

It is not built into heph. `<version>` is a heph release, and the
`checksum` is the content of the `heph-oci-plugin.json.sha256` asset that
release publishes beside the manifest. A local build is named with `path:` to
its manifest instead of `url:`.

`heph tool plugins` lists it once it loads, with `heph.oci.docker`, and
`heph inspect functions` prints the function's documentation.

Without it, a consumer of a credential presenting through `oci.docker` is
refused before anything is acquired, naming the plugin (see
[What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins)):

```
credential //auth:ghcr presents through `oci.docker`, the `oci` plugin's presenter, and this
workspace does not configure the `oci` plugin: add its entry (`path:` or `url:` of its
manifest) to `plugins:` in `.hephconfig`
```

The registry drivers need no tool. A target that runs a registry CLI itself
declares it as a tool target, never takes it from the host. The builtin `nix`
driver gives the same pinned CLI on all three platforms (it needs `nix` on the
host):

```python
# //tools/BUILD
NIXPKGS = "github:NixOS/nixpkgs/<pinned commit>"

target(name = "docker", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.docker-client"], programs = ["docker"])   # the CLI only, no daemon
target(name = "crane",  driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.crane"],         programs = ["crane"])
target(name = "skopeo", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.skopeo"],        programs = ["skopeo"])
target(name = "podman", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.podman"],        programs = ["podman"])
```

A consumer names one in `tools` (`tools = ["//tools:crane"]`). The CLI already
on heph's `PATH` (a devenv shell, Homebrew) is `//@heph/bin:<name>`, heph's
host-binary target, with nothing pinned. crane and skopeo talk to the registry
directly; `docker` and `podman` push and pull through a daemon or a local
store, which the target reaches as described under
[Recipes](#the-docker-cli-crane-skopeo-and-podman).

## What the target sees

| Presentation | Environment | Files (gone with the sandbox) | `PATH` |
|---|---|---|---|
| `heph.oci.docker([...])` | `DOCKER_CONFIG`, a generated directory | `config.json` in it: `{"credHelpers": {"<registry>": "heph-<id>", …}}`, one entry per listed registry, spelled as listed | the directory holding each credential's `docker-credential-heph-<id>` shim, right after the target's own tools |

`<id>` is 12 hex digits derived from the credential's address, so each
credential has its own helper. Nothing secret is on disk. `config.json` names a
helper and no password: each time a client needs a registry's password it runs
`docker-credential-heph-<id> get`, which asks the running heph, and heph answers
from that credential's chain (re-acquiring it if it has expired).
`cat "$DOCKER_CONFIG/config.json"` inside the target shows the registries it
covers and which helper answers each.

<!-- tested: crates/e2e/tests/credential.rs::the_docker_helper_writes_a_shim_and_puts_it_on_path; nothing on disk, crates/bin-e2e/tests/auth_helper.rs::helper_material_never_touches_disk -->

A target that names several `heph.oci.docker` credentials gets **one**
`DOCKER_CONFIG`: Docker reads a single config, so heph merges every credential's
registries into its `credHelpers`, each pointing at its own credential's shim.
One registry listed by two of the target's credentials is refused, naming both
credentials and the registry: Docker asks one helper per registry, and which
identity should answer is not heph's to guess.

<!-- tested: crates/e2e/tests/credential.rs::two_docker_credentials_for_two_registries_share_one_config, crates/e2e/tests/credential.rs::two_docker_credentials_for_one_registry_are_refused -->

`DOCKER_CONFIG` replaces `~/.docker` for the whole run, so the host's
`auths`, `credsStore`, `currentContext` and CLI plugins are not there: a
`docker login` on the host changes nothing, and the docker CLI talks to
`DOCKER_HOST` or the default socket rather than to the host's current context.

## Credentials

### `heph.oci.docker` and the `oci.docker` presenter

**`heph.oci.docker(registries, username = None)`** is a presentation: it
presents the credential to every Docker-helper client (the docker CLI, and
this plugin's registry drivers) for the registries listed.

| Presenter | How it is presented | Wire shape |
|---|---|---|
| `oci.docker` | a generated `DOCKER_CONFIG` directory pointing per-registry at the credential's `docker-credential-heph-<id>` shim, merged across the target's `oci.docker` credentials | the bare registry URL on stdin; `{"ServerURL","Username","Secret"}` on stdout, `Username` = the material's own, else `username` |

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
name `docker` in a presentation directory, and claims each registry it lists,
so two credentials of one target cannot both answer for one registry. Docker's `store` and `erase` reach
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
`docker-credential-heph-<id>` shim it names the same way the docker CLI would. The pinned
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

Every recipe is two halves: a credential (`driver = "auth.credential"`) whose
material has a `username` and a password, presented with
`heph.oci.docker([...])`, and consumers that name it in `credentials`. Each
material is looked up by field name: the secret under `token`, `password`,
`secret` or `value`, the username under `username` or `user`.

### ghcr.io: `gh auth token` on a laptop, the job's token on Actions

`heph.gh.cli_token()` and `heph.gh.job_token()` yield a bearer token with no
username, which the registry drivers refuse (see
[Troubleshooting](#troubleshooting)). Write the two sources out with the
username ghcr.io expects (it accepts any name; `x-access-token` is GitHub's
convention):

```python
# //auth/BUILD
ghcr = target(
    name    = "ghcr",
    driver  = "auth.credential",
    sources = [
        # GitHub Actions: the workflow sets USERNAME and PASSWORD (below).
        # An `env` source names each field after its variable, lowercased.
        heph.auth.env(["USERNAME", "PASSWORD"], when = "env:GITHUB_ACTIONS"),
        # Laptop: the developer's gh login. The raw output is the password.
        heph.auth.exec(
            ["gh", "auth", "token"],
            kind   = "basic",
            fields = {"username": heph.auth.literal("x-access-token")},
            login  = [["gh", "auth", "login"]],
            tools  = ["//tools:gh"],
        ),
    ],
    present = heph.oci.docker(["ghcr.io"]),
)

# //app/BUILD
target(name = "push", driver = "oci.push", image = ":img",
       ref = "ghcr.io/acme/app:${image_hashout}", credentials = ["//auth:ghcr"])
```

`//tools:gh` is declared on [the `gh` page](gh.md#setup). Pushing needs the
`write:packages` scope, which `gh auth login` does not ask for by default:
`gh auth refresh --scopes write:packages` adds it.

```sh
heph auth status                  # one row per credential; non-zero unless all are ok
heph auth login //auth:ghcr       # runs `gh auth login` from //tools:gh
heph auth explain //auth:ghcr     # which source applies here, and why
```

On Actions, the job's `GITHUB_TOKEN` reaches the current repository's
packages, and the job grants the permission:

```yaml
permissions:
  contents: read
  packages: write        # to push; `read` to pull
steps:
  - uses: actions/checkout@v4
  - run: heph run //app:push
    env:
      USERNAME: ${{ github.actor }}
      PASSWORD: ${{ secrets.GITHUB_TOKEN }}
```

### Amazon ECR

`heph.aws.ecr_login` yields ECR's password with the username `AWS` already
set; present it with `heph.oci.docker([<registry>])`.
[Pushing to Amazon ECR](aws.md#pushing-to-amazon-ecr) on the `aws` page has
the credential, the AWS identity it runs as, and an `oci.push` and a
`crane copy` consumer. Any recipe below takes `//auth:ecr` in place of
`//auth:ghcr`.

### Google Artifact Registry

`heph.gcp.access_token` yields a bearer token with no username, so write the
source out with Artifact Registry's username, `oauth2accesstoken` (see
[`heph.gcp.access_token`](gcp.md#hephgcpaccess_token) for why it reads
`config-helper`):

```python
# //auth/BUILD
gar = target(
    name    = "gar",
    driver  = "auth.credential",
    sources = [heph.auth.exec(
        ["gcloud", "config", "config-helper", "--format=json"],
        kind    = "basic",
        fields  = {"username": heph.auth.literal("oauth2accesstoken"),
                   "password": "credential.access_token"},
        expires = "credential.token_expiry",
        login   = [["gcloud", "auth", "login"]],
        tools   = ["//tools:gcloud"],
    )],
    present = heph.oci.docker(["europe-docker.pkg.dev"]),
)
```

### The registry drivers

`oci.pull`, `oci.push`, `oci.exists` and `oci.tag` take `credentials`
directly, and need no CLI and no daemon:

<!-- tested (an uncovered registry fails before the network, for all four): crates/e2e/tests/oci_credential.rs::a_pull_whose_credentials_do_not_cover_the_registry_fails_before_the_network, ::a_push_whose_credentials_do_not_cover_the_registry_fails_before_the_network, ::exists_and_tag_whose_credentials_do_not_cover_the_registry_fail_before_the_network -->
```python
# //app/BUILD
target(name = "base", driver = "oci.pull", layout = True,
       ref = "ghcr.io/acme/base@sha256:…", credentials = ["//auth:ghcr"])
target(name = "img", driver = "oci.image", base = ":base", layers = [":bin"])  # :bin, an oci.layer
target(name = "push", driver = "oci.push", image = ":img",
       ref = "ghcr.io/acme/app:${image_hashout}", credentials = ["//auth:ghcr"])
target(name = "published", driver = "oci.exists", ref = "${read://app:push}",
       credentials = ["//auth:ghcr"])
target(name = "release", driver = "oci.tag", ref = "${read://app:push}",
       tags = ["latest"], credentials = ["//auth:ghcr"])
```

A credential **covers** a registry when its `heph.oci.docker([...])` lists it,
after normalization (scheme, path, and the Docker Hub aliases). The driver
works out the registry from `ref`, then:

- exactly one of the target's credentials covers it: the request goes as that
  credential;
- none does: the target fails before any request, naming the registry;
- more than one does: refused, since a request carries one identity.

So a target that reads from one registry and writes to another lists one
credential for each, and each credential lists only the registries its
identity is for. A target naming no `credentials` is anonymous;
`ambient_credentials = True` uses the host's own docker login instead (see
[the three modes](#registry-drivers-ocipull-ocipush-ociexists-and-ocitag)).

### Two registries: pull from GHCR, push to ECR

A target that reads from one registry and writes to another names one
credential per registry. A CLI sees them as one `DOCKER_CONFIG` whose
`credHelpers` sends each registry to its own credential's helper, so
`crane copy` (or `docker pull` then `docker push`) works across both:

<!-- tested: crates/e2e/tests/credential.rs::two_docker_credentials_for_two_registries_share_one_config -->
```python
# //auth/BUILD: //auth:ghcr as in the ghcr.io recipe, and
ECR = "111111111111.dkr.ecr.eu-west-1.amazonaws.com"
ecr = target(
    name    = "ecr",
    driver  = "auth.credential",
    sources = [heph.aws.ecr_login(tools = "//tools:aws", registry = ECR,
                                  credentials = ["//auth:aws"])],
    present = heph.oci.docker([ECR]),
)

# //app/BUILD
target(name = "mirror", driver = "bash", tools = ["//tools:crane"],
       credentials = ["//auth:ghcr", "//auth:ecr"], cache = False,
       run = "crane copy ghcr.io/acme/base:1.2 "
             + "111111111111.dkr.ecr.eu-west-1.amazonaws.com/base:1.2")
```

The registry drivers take the same pair, and pick, per request, the one
credential that covers its registry. Each credential lists only its own
registry: if both listed `ghcr.io`, the target would be refused, naming both.

### The docker CLI, crane, skopeo and podman

Each reads the same `DOCKER_CONFIG`. A CLI target may list several
`heph.oci.docker` credentials: they merge into one `config.json`, each
registry pointing at its own credential's helper, so `crane copy` between two
registries works as the registry drivers do. One registry listed by two of
them is refused at parse, naming both (see above). Registry targets act on
live state, so they are `cache = False`.

<!-- tested: crates/e2e/tests/credential.rs::two_docker_credentials_for_two_registries_share_one_config -->

<!-- tested (the shim and config.json a CLI reads): crates/e2e/tests/credential.rs::the_docker_helper_writes_a_shim_and_puts_it_on_path -->
```python
# //app/BUILD
# A `docker load` archive, tagged `heph:latest` inside.
target(name = "tar", driver = "oci.image", base = ":base", layers = [":bin"],
       format = "docker", out = "app.tar")

# crane: no daemon. Copies between registries, or pushes an archive.
target(name = "promote", driver = "bash", tools = ["//tools:crane"],
       credentials = ["//auth:ghcr"], cache = False,
       run = "crane copy ghcr.io/acme/app:candidate ghcr.io/acme/app:prod")

# skopeo: reads DOCKER_CONFIG only through --authfile.
target(name = "push_skopeo", driver = "bash", tools = ["//tools:skopeo"],
       deps = {"img": ":tar"}, credentials = ["//auth:ghcr"], cache = False,
       run = "skopeo --insecure-policy copy --authfile \"$DOCKER_CONFIG/config.json\" "
             + "docker-archive:$SRC_IMG docker://ghcr.io/acme/app:1.2")

# docker: the CLI asks the helper; the daemon does the transfer.
target(name = "push_docker", driver = "bash", tools = ["//tools:docker"],
       deps = {"img": ":tar"}, credentials = ["//auth:ghcr"], cache = False,
       runtime_pass_env = ["DOCKER_HOST"],
       run = ["docker load -i $SRC_IMG",
              "docker tag heph:latest ghcr.io/acme/app:1.2",
              "docker push ghcr.io/acme/app:1.2"])
```

- **crane** reads `DOCKER_CONFIG` as the docker CLI does. `crane push
  $SRC_IMG <ref>` pushes an archive; `crane pull <ref> out.tar` pulls one.
- **skopeo** and **podman** read an `auth.json`, not `DOCKER_CONFIG`: pass
  `--authfile "$DOCKER_CONFIG/config.json"`, which takes the same
  `credHelpers`. skopeo's `--insecure-policy` skips the signature policy file
  (`/etc/containers/policy.json`), which the sandbox does not have; give it
  `--policy <file>` instead to check signatures. podman additionally needs its
  own image store and, on macOS, its machine, both found through `HOME`
  (`runtime_pass_env = ["HOME"]`): `podman push --authfile
  "$DOCKER_CONFIG/config.json" <image> <ref>`.
- **docker** needs a daemon. With `DOCKER_CONFIG` replaced, the host's docker
  context is gone, so the CLI uses `DOCKER_HOST` (passed through, unhashed, by
  `runtime_pass_env`) or else `/var/run/docker.sock`. On Docker Desktop for
  macOS that symlink exists only when "Allow the default Docker socket" is on;
  otherwise export `DOCKER_HOST=unix://$HOME/.docker/run/docker.sock` in the
  shell that runs heph.

### Docker Hub

The registry drivers treat `docker.io`, `index.docker.io`,
`registry-1.docker.io` and `https://index.docker.io/v1/` as one registry, so
`heph.oci.docker(["docker.io"])` covers `alpine` and `acme/app`. The docker
CLI and crane are stricter: they ask for Docker Hub under the key
`https://index.docker.io/v1/` exactly, and skopeo and podman under
`docker.io`. A credential every client uses lists both:

```python
hub = target(
    name    = "hub",
    driver  = "auth.credential",
    # A Docker Hub access token as the password, under the account name.
    sources = [heph.auth.env(["USERNAME", "PASSWORD"])],
    present = heph.oci.docker(["https://index.docker.io/v1/", "docker.io"]),
)
```

## Troubleshooting

- `heph auth status` says which credentials apply here; `heph auth explain
  //auth:ghcr` prints the whole chain: each source, why it was skipped, which
  won, and what it yields against what `oci.docker` accepts. `heph tool
  plugins` shows whether `oci` (and `aws`, `gh` or `gcp`, for the sources that
  use them) loaded.
- The plugin is not configured. A consumer of an `oci.docker` presentation is
  refused before anything is acquired:

  ```
  credential //auth:ghcr presents through `oci.docker`, the `oci` plugin's presenter, and this
  workspace does not configure the `oci` plugin: add its entry (`path:` or `url:` of its
  manifest) to `plugins:` in `.hephconfig`
  ```
  <!-- tested: crates/bin-e2e/tests/auth_helper.rs::a_dlopened_presenter_renders_a_helper_response -->

  A BUILD file calling `heph.oci.docker` without it fails at evaluation with
  `heph.oci.docker: no plugin named "oci"`.
- `` no declared credential covers registry "quay.io". A target that names `credentials` authenticates with those only — never with the host's own docker login — so list "quay.io" in a credential's `heph.oci.docker([...])` presentation, or add a credential that does ``:
  the registry in `ref` is in no credential's list. A trailing `. Not a docker
  presentation, so not consulted: //auth:x` names a credential presented some
  other way (plain `env`, say).
  <!-- tested: crates/e2e/tests/oci_credential.rs::a_pull_whose_credentials_do_not_cover_the_registry_fails_before_the_network -->
- `` registry "ghcr.io" is covered by more than one declared credential (//auth:a, //auth:b); a request carries one identity, so drop it from all but one ``.
- `` the credential's material has a token but no username. A registry takes a token as the password of basic auth, under a username it chooses — give the material a `username` field … ``:
  the source yields a bare token (`heph.gh.cli_token`, `heph.gh.job_token`,
  `heph.gcp.access_token`). Write it out as `heph.auth.exec` with `kind =
  "basic"` and `fields = {"username": heph.auth.literal("…")}`, as the ghcr.io
  and Artifact Registry recipes do.
- `` … (the request was anonymous: this target names no `credentials` and does not set `ambient_credentials = True`. A private image needs one of them) ``:
  the registry refused a request that carried no identity. Add `credentials`.
- `` the request for "https://index.docker.io/v1/" matches none of the declared docker.io ``,
  from the helper inside a CLI target: the CLI asked for a key the
  presentation does not list. See [Docker Hub](#docker-hub).
  <!-- tested: crates/plugin-oci/src/pluginoci/credential_tests.rs::an_unmatched_helper_request_fails_naming_the_declared_ones -->
- `` //app:t sets both `credentials` and `ambient_credentials` `` is refused
  at parse: pick one.
- `` oci_pull: "ghcr.io/acme/base:1" is pulled with credentials, so the tag resolves against whichever identity ran it … ``
  (a warning): pin `ref` by `@sha256:`, or set `cache = False` (see
  [above](#registry-drivers-ocipull-ocipush-ociexists-and-ocitag)).
- `` the docker credential helper needs at least one entry in `registries` … ``:
  `heph.oci.docker([])`.
- A CLI that still says `unauthorized` with the helper in place: run
  `cat "$DOCKER_CONFIG/config.json"` in the target and compare the keys with
  the registry the CLI names. skopeo and podman without `--authfile` never look
  at `DOCKER_CONFIG`.
