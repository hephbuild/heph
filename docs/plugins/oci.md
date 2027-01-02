# The `oci` plugin

The `oci` plugin builds, pulls and pushes container images. For credentials, it
provides:

- the `oci.docker` presenter, which uses the Docker credential helper protocol
  through a generated `DOCKER_CONFIG`
- the BUILD function `heph.oci.docker`

Its registry drivers (`oci.pull`, `oci.push`, `oci.exists`, `oci.tag`) read that
presentation to authenticate. The credential model is in
[docs/CREDENTIALS.md](../CREDENTIALS.md).

## Setup

The plugin ships as the `plugin-oci` cdylib, which holds `oci.docker` and the
drivers. A workspace needs it if it does one of these:

- it uses the plugin's drivers
- it calls `heph.oci.docker`
- it presents through a `helper` that names `"oci.docker"`

Such a workspace adds the plugin's manifest to `plugins:` in `.hephconfig`:

```yaml
plugins:
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/plugin-oci.json
    checksum: sha256:…   # pins the manifest; the manifest pins the cdylib
```

The plugin is not built into heph. `<version>` is a heph release. The `checksum`
is the content of the `plugin-oci.json.sha256` asset, which that release
publishes beside the manifest. For a local build, write `path:` to its manifest
instead of `url:`.

`heph tool plugin list` lists the plugin once it loads, with `heph.oci.docker`.
`heph inspect functions` prints the function's documentation.

Without the plugin, heph refuses a consumer of a credential that presents
through `oci.docker`, before anything is acquired. The error names the plugin
(see [What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins)):

```
credential //auth:ghcr presents through `oci.docker`, the `oci` plugin's presenter, and this
workspace does not configure the `oci` plugin: add its entry (`path:` or `url:` of its
manifest) to `plugins:` in `.hephconfig`
```

The registry drivers need no tool. A target that runs a registry CLI itself
must declare it as a tool target, because it never gets the CLI from the host.
The builtin `nix` driver gives the same pinned CLI on all three platforms (it
needs `nix` on the host):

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

A consumer names one in `tools` (`tools = ["//tools:crane"]`). For the CLI
already on heph's `PATH` (a devenv shell, Homebrew), write `//@heph/bin:<name>`,
which is heph's target for a program of the host. Nothing is pinned then.

crane and skopeo connect to the registry directly. `docker` and `podman` push and
pull through a daemon or a local store.
[Recipes](#the-docker-cli-crane-skopeo-and-podman) says how the target reaches
it.

## What the target sees

| Presentation | Environment | Files (deleted with the sandbox) | `PATH` |
|---|---|---|---|
| `heph.oci.docker([...])` | `DOCKER_CONFIG`, a generated directory | `config.json` in it: `{"credHelpers": {"<registry>": "heph-<id>", …}}`. It has one entry per listed registry, spelled as in the list | the directory that holds each credential's `docker-credential-heph-<id>` shim, right after the target's own tools |

`<id>` is 12 hex digits derived from the credential's address, so each
credential has its own helper.

Nothing secret is on disk. `config.json` names a helper and no password. Each
time a client needs a registry's password, it runs
`docker-credential-heph-<id> get`, which asks the running heph. heph answers from
that credential's chain, and acquires the material again if it expired.
`cat "$DOCKER_CONFIG/config.json"` inside the target shows the registries it
covers, and which helper answers for each.

<!-- tested: crates/e2e/tests/credential.rs::the_docker_helper_writes_a_shim_and_puts_it_on_path; nothing on disk, crates/bin-e2e/tests/auth_helper.rs::helper_material_never_touches_disk -->

A target that names several `heph.oci.docker` credentials gets **one**
`DOCKER_CONFIG`, because Docker reads a single config. heph merges every
credential's registries into its `credHelpers`. Each registry names the shim of
its own credential.

heph refuses two credentials of one target that list the same registry. The error
names both credentials and the registry. Docker asks one helper per registry, and
heph does not guess which identity must answer.

<!-- tested: crates/e2e/tests/credential.rs::two_docker_credentials_for_two_registries_share_one_config, crates/e2e/tests/credential.rs::two_docker_credentials_for_one_registry_are_refused -->

`DOCKER_CONFIG` replaces `~/.docker` for the whole run. So the host's `auths`,
`credsStore`, `currentContext` and CLI plugins are not there. A `docker login` on
the host changes nothing. The docker CLI uses `DOCKER_HOST` or the default
socket, and not the host's current context.

## Credentials

### `heph.oci.docker` and the `oci.docker` presenter

**`heph.oci.docker(registries, username = None)`** is a presentation. It presents
the credential, for the listed registries, to every client that uses Docker
credential helpers: the docker CLI, and this plugin's registry drivers.

| Presenter | How it is presented | Wire shape |
|---|---|---|
| `oci.docker` | a generated `DOCKER_CONFIG` directory, merged across the target's `oci.docker` credentials. For each registry, it names the credential's `docker-credential-heph-<id>` shim | the bare registry URL on stdin; `{"ServerURL","Username","Secret"}` on stdout. `Username` is the material's own, else `username` |

`username` is the name that the helper answers with for a credential that has
only a token. A registry takes a bearer token as the password of basic auth. The
username is a convention of the registry, and no token source knows it:

- `oauth2accesstoken` for Artifact Registry
- `AWS` for ECR
- any name for ghcr.io (`x-access-token`)

The material's own `username` wins, because it belongs to the identity. heph uses
the `username` argument only when the material has none.

**Without `username`, the presentation accepts only `basic` material** (a
`username` and a password or token). So the kind check refuses a source that has
only a token (`bearer`) at parse, and the error ends with what to set. If heph
learns what a source yields only at acquire, it refuses the source then, before
anything is presented.

The helper never answers with the docker CLI's `<token>` marker (an OAuth refresh
token to exchange) unless you ask for it with `username = "<token>"`.

`oci.docker` is the only presentation that changes `PATH`, because Docker finds a
helper by the name of its executable. Its shim directory comes right after the
target's own tools, so a declared tool of the same name wins.

The presenter owns the name `docker` in a presentation directory. It also claims
each registry it lists, so two credentials of one target cannot both answer for
one registry. Docker also sends it `store` and `erase` requests. It answers them
with nothing and changes nothing, because the material belongs to the chain, not
to the tool. A helper names it `"oci.docker"`. Older heph versions called it the
`"docker"` dialect.

For Amazon ECR, [`heph.aws.ecr_login`](aws.md#hephawsecr_login) yields the
password. Present it with `heph.oci.docker`.

### Registry drivers: `oci.pull`, `oci.push`, `oci.exists` and `oci.tag`

These drivers use the registry protocol in heph's own process and start no tool,
so they inherit no presented environment. Instead, they read the one presentation
that a registry client already understands, the Docker helper:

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

`oci.exists` and `oci.tag` act on the registry as it is when they run. So heph
caches neither, and both run every time they are requested. `oci.exists` is a
check, and does not decide whether another target runs from the cache. Each
writes `<name>.ref` as the pinned `registry/repository@digest`. `oci.push` writes
the `registry/repository:tag` it pushed to.

`oci.exists` counts an image as missing only when the registry says it is
unknown (a 404, `MANIFEST_UNKNOWN` or `NAME_UNKNOWN`). Its error quotes the
registry's answer. A 401 or a 403 is a different error. The details:

- The token exchange runs before any manifest request. If the registry's token
  endpoint refuses a credential, the error names the registry. heph does not send
  an anonymous request, whose answer would be "missing".
- A registry that challenges with Basic has no exchange. It checks the credential
  on the manifest request, which then fails with a 401. That is an error too.
- One case looks the same to every client. A registry can hide private
  repositories behind a 404. To an identity that may not read the image, it gives
  the same answer as for an image that is not there.

`oci.tag` needs push access. It pushes the manifest's own bytes again under each
tag. So every tag resolves to the same digest as `ref`, and a multi-platform list
gets the tag as a whole.

- It moves a tag that already exists, and gives no message.
- For a tag that already points at the image, it sends a `HEAD` and writes
  nothing. So another run costs the registry reads, not writes.
- It does not move the tags atomically. Each tag is its own request, so after a
  failure the earlier tags stay moved. The error names them, and another run moves
  the rest.

`oci.push` and `oci.tag` try a request again when the registry refuses it only
for the moment: HTTP 429, an envelope coded `TOOMANYREQUESTS`, or a 502, 503 or
504. They send it at most six times in all. The waits between have jitter and
grow from 0.5s to 8s. They do not try again after a 500. A repeated blob upload
starts from the beginning.

A registry with a low limit on writes can still refuse part of a large batch. ECR
allows about 10 manifest writes a second per account and region, and every push
and tag writes at least one. To limit how many run at once, use a custom pool, on
both the push targets and the tag targets:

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

The driver reads `credHelpers` from the presented `DOCKER_CONFIG`. It calls the
`docker-credential-heph-<id>` shim named there, as the docker CLI would. So the
pinned source and the refresh rules apply as they do for any other consumer.

The driver sends the answer as basic auth. A registry takes a token as the
password, under a username that the registry chooses:

- ghcr.io and GitLab accept any name.
- Google Artifact Registry needs `oauth2accesstoken`.
- ECR needs `AWS`.
- Docker Hub needs your account name.

For a source that has only a token, give the name with `username` on
`heph.oci.docker` (above).

The driver refuses an answer whose `Username` is the docker CLI's `<token>`
marker, which means an OAuth refresh token to exchange. If the driver sent it
unchanged, it would be a raw bearer token that skips the registry's token
exchange. Registries reject that for a personal access token.

With declared `credentials`, the driver always authenticates with basic auth.
`ambient_credentials` turns a Docker `identitytoken` into a bearer token.

**Three modes, chosen in the BUILD file:**

| The target sets | It authenticates as |
|---|---|
| nothing (the default) | anonymous |
| `credentials = [...]` | those credentials only |
| `ambient_credentials = True` | the host's own Docker config (`~/.docker/config.json`, its `credsStore`/`credHelpers`, podman's `auth.json`). It is anonymous for a registry that config has nothing for |

The default is anonymous, not the host's login. heph does not use an identity
that nobody declared. Otherwise, the same BUILD file would make different
requests on a laptop and on a runner. A developer who wants their own
`docker login` sets `ambient_credentials`. It is in the BUILD file, where a
reviewer sees it. A failed anonymous request says that it was anonymous, and
names both attributes.

heph refuses, at parse, a target that sets both attributes. With `credentials`,
a registry that none of them covers is an error that names the registry. heph
also refuses two credentials that cover one registry. If heph used another
identity instead, a typo in a declaration could run the request as someone else.

`heph.oci.docker([...])` must list the registry. heph normalizes the scheme, the
path and the Docker Hub aliases (`docker.io`, `index.docker.io`,
`registry-1.docker.io`), so `["docker.io"]` covers `alpine`. The driver does not
use a credential presented as plain `env`, and the error names it.

`oci.pull` is cacheable, so the rule under
[Two more cases that need care](../CREDENTIALS.md#two-more-cases-that-need-care)
applies directly. Both the local and the remote cache are on by default. So a
pull that uses a credential and is not pinned meets all three conditions of the
risk described on that page: a gated read of a mutable reference, a cacheable
target, and a shared remote cache.

The tag resolves against the caller's identity. Some registries filter a tag by
permission, such as an Artifactory or Nexus virtual repository. With such a
registry, the shared remote cache can serve one identity's image to another. The
driver warns at parse. Pin by `@sha256:`, or set `cache = False`.

heph stores a pull that is pinned by digest in the remote cache like any other,
also when it uses a credential. Anyone who can read the remote cache can read the
image. So pinning restores reproducibility, not access control.

`oci.docker_build` does not take `credentials`. Its `docker buildx` reads
`DOCKER_CONFIG` for more than auth: contexts, builder instances, and on Docker
Desktop the `cli-plugins` directory that holds buildx itself. A generated
directory would break the build and not authenticate it. For a private base image,
use `oci.pull(layout = True, credentials = [...])` and `bases`. That is also the
hermetic way to use one.

## The CAs added to this machine

The docker CLI of `oci.docker_build`, of its platform probe and of `oci.runner` gets
[the CAs added to this machine](../EXEC_RUNNERS.md#the-cas-added-to-this-machine). heph
sets `SSL_CERT_FILE` in the environment of the CLI. The CAs are never in a build
argument, a label or a cache key.

They reach only the CLI. A docker daemon or a BuildKit container pulls images with its
own CAs, and a `RUN` step has those of its image. heph does not give CAs to either. If a
build fails with a certificate error such as `x509: certificate signed by unknown
authority`, add the CA where the failed step runs. `heph inspect network --check <host>`
shows which CA signed the server's certificate.

The same is true of `oci.runner`: heph starts its container with `docker run`, and the
docker daemon pulls the image. So the daemon must trust the CA of your network itself.

| What failed | Where the CA goes |
|---|---|
| a `RUN` step | the image. Stage the CA through `context`, and install it in a step before the download, for example with `update-ca-certificates` |
| the pull of a base image | the docker daemon, or the BuildKit container of your builder (`[registry."<host>"]` with `ca` in its `buildkitd.toml`). Or use `oci.pull(layout = True)` and `bases`: heph then pulls the image itself |

On macOS, a docker CLI that reads only the system's CA store ignores `SSL_CERT_FILE`, and
already has the CAs added to that store.

`secrets` of `oci.docker_build` cannot read `SSL_CERT_FILE`. The value is a path of this
machine, and a build could write it into the image. When the target runs, heph refuses
`id=x,env=SSL_CERT_FILE`. It also refuses `id=SSL_CERT_FILE` without `env`, because buildx
then reads the variable of that name. To give a build a CA file, stage it through
`context`.
<!-- tested: crates/plugin-oci/src/pluginoci/docker_build.rs::run_rejects_a_secret_from_the_ca_variable -->

The helper of a declared credential gets the same CAs when `oci.pull`, `oci.push`,
`oci.tag` or `oci.exists` runs it. If the credential itself sets `SSL_CERT_FILE`, that
value stays. With `ambient_credentials = True`, a helper that the host's Docker config
names does not get the CAs. It has only the environment that heph was started with. If it
needs another CA, set the variable that it reads before you start heph.
<!-- tested: crates/plugin-oci/src/pluginoci/auth.rs::the_helper_of_every_registry_driver_gets_the_added_cas -->

Targets that run in a container of `oci.runner` get these CAs together with those of the
container: [Runners](../EXEC_RUNNERS.md#runners) has the conditions.

## Recipes

Every recipe has two parts: a credential (`driver = "auth.credential"`) presented
with `heph.oci.docker([...])`, and consumers that name it in `credentials`.

The presenter finds each value of the material by its field name. The secret is
under `token`, `password`, `secret` or `value`. The username is under `username`
or `user`. A source that has only a token takes the registry's username from
`heph.oci.docker(..., username = "…")`.

### ghcr.io: `gh auth token` on a laptop, the job's token on Actions

`heph.gh.cli_token()` and `heph.gh.job_token()` yield a bearer token with no
username. ghcr.io accepts the token with any username. `x-access-token` is
GitHub's convention:

```python
# //auth/BUILD
ghcr = target(
    name    = "ghcr",
    driver  = "auth.credential",
    sources = [
        # GitHub Actions: the job's token. The workflow exports it (below).
        heph.gh.job_token(when = "ci:gh.actions"),
        # Laptop: the developer's gh login.
        heph.gh.cli_token(tools = "//tools:gh"),
    ],
    present = heph.oci.docker(["ghcr.io"], username = "x-access-token"),
)

# //app/BUILD
target(name = "push", driver = "oci.push", image = ":img",
       ref = "ghcr.io/acme/app:${image_hashout}", credentials = ["//auth:ghcr"])
```

[The `gh` page](gh.md#setup) declares `//tools:gh`. Pushing needs the
`write:packages` scope, which `gh auth login` does not ask for by default. To add
it, run `gh auth refresh --scopes write:packages`.

```sh
heph auth status                  # one row per credential; non-zero unless all are ok
heph auth login //auth:ghcr       # runs `gh auth login` from //tools:gh
heph auth explain //auth:ghcr     # which source applies here, and why
```

On Actions, the job's `GITHUB_TOKEN` reaches the packages of the current
repository. The job grants the permission:

```yaml
permissions:
  contents: read
  packages: write        # to push; `read` to pull
steps:
  - uses: actions/checkout@v4
  - run: heph run //app:push
    env:
      GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}
```

### Amazon ECR

`heph.aws.ecr_login` yields ECR's password with the username `AWS` already
set. Present it with `heph.oci.docker([<registry>])`.
[Pushing to Amazon ECR](aws.md#pushing-to-amazon-ecr) on the `aws` page has
the credential, the AWS identity it runs as, and two consumers: an `oci.push`
and a `crane copy`. In any recipe below, you can use `//auth:ecr` in place of
`//auth:ghcr`.

### Google Artifact Registry

[`heph.gcp.access_token`](gcp.md#hephgcpaccess_token) yields gcloud's login
as a bearer token with no username. Artifact Registry takes it with the username
`oauth2accesstoken`:

```python
# //auth/BUILD
gar = target(
    name    = "gar",
    driver  = "auth.credential",
    sources = [heph.gcp.access_token(tools = "//tools:gcloud")],
    present = heph.oci.docker(["europe-docker.pkg.dev"], username = "oauth2accesstoken"),
)
```

<!-- tested: crates/e2e/tests/credential.rs::a_bearer_token_answers_docker_under_the_configured_username -->


### The registry drivers

`oci.pull`, `oci.push`, `oci.exists` and `oci.tag` take `credentials`
directly. They need no CLI and no daemon:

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
after normalization (scheme, path, and the Docker Hub aliases). The driver finds
the registry in `ref`. Then:

- If exactly one of the target's credentials covers it, the driver sends the
  request with that credential.
- If none does, the target fails before any request, and the error names the
  registry.
- If more than one does, the driver refuses, because a request has one identity.

So a target that reads from one registry and writes to another lists one
credential for each. Each credential lists only the registries that its identity
is for. A target that names no `credentials` is anonymous. With
`ambient_credentials = True`, it uses the host's own docker login instead (see
[the three modes](#registry-drivers-ocipull-ocipush-ociexists-and-ocitag)).

### Two registries: pull from GHCR, push to ECR

A target that reads from one registry and writes to another names one
credential per registry. A CLI sees them as one `DOCKER_CONFIG`, whose
`credHelpers` names the right helper for each registry. So `crane copy` (or
`docker pull` then `docker push`) works across both:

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

The registry drivers take the same two credentials. For each request, they use
the one that covers its registry. Each credential lists only its own registry. If
both listed `ghcr.io`, heph would refuse the target and name both.

### The docker CLI, crane, skopeo and podman

Each of these reads the same `DOCKER_CONFIG`. A CLI target may list several
`heph.oci.docker` credentials. heph merges them into one `config.json`, in which
each registry names the helper of its own credential. So `crane copy` between two
registries works as the registry drivers do. If two credentials list one
registry, heph refuses the target at parse and names both (see above). Registry
targets act on live state, so they are `cache = False`.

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

- **crane** reads `DOCKER_CONFIG` as the docker CLI does.
  `crane push $SRC_IMG <ref>` pushes an archive, and `crane pull <ref> out.tar`
  pulls one.
- **skopeo** and **podman** read an `auth.json`, not `DOCKER_CONFIG`. Pass
  `--authfile "$DOCKER_CONFIG/config.json"`, which takes the same `credHelpers`.
  - skopeo's `--insecure-policy` skips the signature policy file
    (`/etc/containers/policy.json`), which the sandbox does not have. To check
    signatures, give it `--policy <file>` instead.
  - podman also needs its own image store and, on macOS, its machine. It finds
    both through `HOME` (`runtime_pass_env = ["HOME"]`). The command is
    `podman push --authfile "$DOCKER_CONFIG/config.json" <image> <ref>`.
- **docker** needs a daemon. heph replaces `DOCKER_CONFIG`, so the CLI does not
  see the host's docker context. It uses `DOCKER_HOST` or else
  `/var/run/docker.sock`. `runtime_pass_env` passes `DOCKER_HOST` through,
  unhashed. On Docker Desktop for macOS, that socket is a symlink, which exists
  only when "Allow the default Docker socket" is on. Otherwise, export
  `DOCKER_HOST=unix://$HOME/.docker/run/docker.sock` in the shell that runs heph.

### Docker Hub

The registry drivers treat `docker.io`, `index.docker.io`,
`registry-1.docker.io` and `https://index.docker.io/v1/` as one registry. So
`heph.oci.docker(["docker.io"])` covers `alpine` and `acme/app`. The CLIs need an
exact key for Docker Hub. The docker CLI and crane ask for
`https://index.docker.io/v1/`, and skopeo and podman ask for `docker.io`. A
credential that every client uses lists both:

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

- `heph auth status` says which credentials apply here.
- `heph auth explain //auth:ghcr` prints the whole chain: each source, why heph
  skipped it, and which source heph chose. It also prints what that source yields
  and what `oci.docker` accepts.
- `heph tool plugin list` shows whether `oci` (and `aws`, `gh` or `gcp`, for
  the sources that use them) loaded.
- The plugin is not configured. heph refuses a consumer of an `oci.docker`
  presentation before anything is acquired:

  ```
  credential //auth:ghcr presents through `oci.docker`, the `oci` plugin's presenter, and this
  workspace does not configure the `oci` plugin: add its entry (`path:` or `url:` of its
  manifest) to `plugins:` in `.hephconfig`
  ```
  <!-- tested: crates/bin-e2e/tests/auth_helper.rs::a_dlopened_presenter_renders_a_helper_response -->

  Without the plugin, a BUILD file that calls `heph.oci.docker` fails at
  evaluation with `heph.oci.docker: no plugin named "oci"`.
- `` no declared credential covers registry "quay.io". A target that names `credentials` authenticates with those only — never with the host's own docker login — so list "quay.io" in a credential's `heph.oci.docker([...])` presentation, or add a credential that does ``:
  the registry in `ref` is in no credential's list. The error may end with
  `. Not a docker presentation, so not consulted: //auth:x`. That names a
  credential presented in another way, such as plain `env`.
  <!-- tested: crates/e2e/tests/oci_credential.rs::a_pull_whose_credentials_do_not_cover_the_registry_fails_before_the_network -->
- `` registry "ghcr.io" is covered by more than one declared credential (//auth:a, //auth:b); a request carries one identity, so drop it from all but one ``.
- `` credential //auth:x: source 1 (…) yields bearer (fields: token), but `oci.docker` needs `username` (spelled username or user); it accepts basic. A registry takes a token as the password of basic auth, under a username of its own convention: pass it as `username = "…"` to `heph.oci.docker` … ``,
  at parse, or at acquire if heph learns only then what the source yields. The
  source yields only a token (`heph.gh.cli_token`, `heph.gh.job_token`,
  `heph.gcp.access_token`) and the presentation names no `username`. Pass the
  registry's username, as the ghcr.io and Artifact Registry recipes do.
  <!-- tested: crates/e2e/tests/credential.rs::a_bearer_token_to_docker_without_a_username_is_refused_before_the_run -->
- `` the credential's material has a token but no username. A registry takes a token as the password of basic auth, under a username it chooses — give the material a `username` field … ``,
  from a registry driver: the helper answered the docker CLI's `<token>`
  marker (`username = "<token>"`), which the drivers do not send.
- `` … (the request was anonymous: this target names no `credentials` and does not set `ambient_credentials = True`. A private image needs one of them) ``:
  the registry refused a request that had no identity. Add `credentials`.
- `` the request for "https://index.docker.io/v1/" matches none of the declared docker.io ``,
  from the helper inside a CLI target: the CLI asked for a key the
  presentation does not list. See [Docker Hub](#docker-hub).
  <!-- tested: crates/plugin-oci/src/pluginoci/credential_tests.rs::an_unmatched_helper_request_fails_naming_the_declared_ones -->
- `` //app:t sets both `credentials` and `ambient_credentials` ``, at parse:
  choose one.
- `` oci_pull: "ghcr.io/acme/base:1" is pulled with credentials, so the tag resolves against whichever identity ran it … ``
  (a warning): pin `ref` by `@sha256:`, or set `cache = False` (see
  [above](#registry-drivers-ocipull-ocipush-ociexists-and-ocitag)).
- `` the docker credential helper needs at least one entry in `registries` … ``:
  `heph.oci.docker([])`.
- A CLI still says `unauthorized`, although the helper is there. Run
  `cat "$DOCKER_CONFIG/config.json"` in the target, and compare the keys with
  the registry that the CLI names. Without `--authfile`, skopeo and podman never
  read `DOCKER_CONFIG`.
