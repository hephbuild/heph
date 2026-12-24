# The `k8s` plugin

The `k8s` plugin carries what heph knows about Kubernetes client credentials:
the `k8s.kubernetes` presenter (the client-go `ExecCredential` a kubeconfig's
`exec` plugin returns) and the BUILD function `heph.k8s.exec_credential`, a
presentation that hands kubectl a kubeconfig whose user calls back into heph.
It is for clusters with no vendor exec plugin; GKE and EKS use their vendors'
own (see [below](#gke-and-eks-use-no-function)). The credential model is in
[docs/CREDENTIALS.md](../CREDENTIALS.md).

## Setup

The plugin ships as its own cdylib, `heph-k8s-plugin`. A workspace that calls
`heph.k8s.exec_credential`, or presents through a `helper` naming
`"k8s.kubernetes"`, adds its manifest to `plugins:` in `.hephconfig`:

```yaml
plugins:
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/heph-k8s-plugin.json
    checksum: sha256:…   # pins the manifest; the manifest pins the cdylib
```

It is not built into heph. `<version>` is a heph release, and the
`checksum` is the content of the `heph-k8s-plugin.json.sha256` asset that
release publishes beside the manifest. A local build is named with `path:` to
its manifest instead of `url:`.

`heph tool plugin list` lists it once it loads, with `heph.k8s.exec_credential`,
and `heph inspect functions` prints the function's documentation. A GKE or EKS
workspace that never calls `heph.k8s.*` needs the `gcp` or `aws` plugin
instead, not this one (see [GKE and EKS use no function](#gke-and-eks-use-no-function)).

Without it, a BUILD file calling `heph.k8s.*` is refused at evaluation, and a
consumer of a credential presenting through `k8s.kubernetes` is refused before
anything is acquired (see [What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins)).

`kubectl` comes from a tool target the consumer lists (`//tools:kubectl`
below), never from the host.

### Tool targets

The builtin `nix` driver gives the same pinned CLIs on all three platforms (it
needs `nix` on the host). `packages` is spliced into the nix expression as
written, so a package with extra components is one parenthesized entry:

```python
# //tools/BUILD
NIXPKGS = "github:NixOS/nixpkgs/<pinned commit>"

target(name = "kubectl", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.kubectl"], programs = ["kubectl"])
target(name = "helm", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.kubernetes-helm"], programs = ["helm"])
target(name = "kustomize", driver = "nix", nixpkgs = NIXPKGS,
       packages = ["pkgs.kustomize"], programs = ["kustomize"])

# GKE: gcloud with its kubectl auth plugin. Two targets over one package, so a
# consumer lists each by name; nix builds the package once.
GCLOUD = ("(pkgs.google-cloud-sdk.withExtraComponents"
          + " [ pkgs.google-cloud-sdk.components.gke-gcloud-auth-plugin ])")
target(name = "gcloud", driver = "nix", nixpkgs = NIXPKGS,
       packages = [GCLOUD], programs = ["gcloud"])
target(name = "gke-gcloud-auth-plugin", driver = "nix", nixpkgs = NIXPKGS,
       packages = [GCLOUD], programs = ["gke-gcloud-auth-plugin"])

# EKS: `//tools:aws`, on the aws page.
```

Each target has one output per program, named after it: what `tools` names.
`gke-gcloud-auth-plugin` runs `gcloud` from `PATH`, so a GKE consumer lists
both. `//tools:aws` is declared on [the `aws` page](aws.md#the-aws-tool-target).

Other ways:

- **The CLI already on heph's `PATH`** (a devenv shell, Homebrew):
  `tools = ["//@heph/bin:kubectl"]`, heph's host-binary target. Nothing is
  pinned: each machine runs the version it has.
- **A download.** kubectl is one static binary per platform
  (`https://dl.k8s.io/release/<version>/bin/<os>/<arch>/kubectl`), so a
  per-platform fetch works too (the `heph.core.matrix` pattern in
  [docs/GH_RELEASES.md](../GH_RELEASES.md)). gcloud is an SDK tree, not one
  binary: use `nix`.

## What the target sees

| Presentation | Environment | Files (`0600`, gone with the sandbox) |
|---|---|---|
| `heph.k8s.exec_credential(user)` | `KUBECONFIG`: the file's path, one per target | `kubernetes/kubeconfig`, generated: a `Config` holding only `users`, one per `exec_credential` credential of the target, each `exec` running `<heph> __auth-helper k8s.kubernetes --socket <run socket> --token <t>` for its own credential |
| a vendor kubeconfig (GKE, EKS) | what the `gcp` or `aws` presentation sets (see [gcp](gcp.md#credentials), [aws](aws.md#what-the-target-sees)) | none from this plugin: the kubeconfig is a dep, an ordinary output |

The command is the absolute path of the running `heph`. The file is JSON,
which kubectl reads as it reads YAML, so every name and argument is a quoted
string whatever it holds. `cat "$KUBECONFIG"` inside the target shows the
users it holds:

```json
{
  "apiVersion": "v1",
  "kind": "Config",
  "users": [
    {
      "name": "onprem-deployer",
      "user": {
        "exec": {
          "apiVersion": "client.authentication.k8s.io/v1beta1",
          "args": ["__auth-helper", "k8s.kubernetes", "--socket", "/…/helper.sock", "--token", "…"],
          "command": "/nix/store/…/bin/heph",
          "interactiveMode": "Never"
        }
      }
    }
  ]
}
```

A target that names several `exec_credential` credentials gets **one**
`KUBECONFIG`: heph merges every credential's user into this file, in name
order, each `exec` calling back for its own credential. Two of the target's
credentials naming one `user` are refused when the target is parsed, naming
both credentials and the user: kubectl takes the first definition of a name,
so one identity would silently lose (see
[Two clusters on one target](#two-clusters-on-one-target)).

<!-- tested: crates/e2e/tests/credential.rs::two_kubernetes_credentials_share_one_kubeconfig, crates/e2e/tests/credential.rs::two_kubernetes_credentials_for_one_user_are_refused, crates/plugin-k8s/src/tests.rs::two_credentials_merge_into_one_kubeconfig -->



Each time kubectl (or helm, or any client-go program) needs a token, it runs
that argv. The helper is a thin client: it asks the run that started the
target, over its socket, and prints the answer, a client-go `ExecCredential`:

```json
{"apiVersion":"client.authentication.k8s.io/v1beta1","kind":"ExecCredential","status":{"token":"…","expirationTimestamp":"2026-12-14T10:00:00Z"}}
```

`expirationTimestamp` is there only when the material has an expiry. kubectl
keeps the token until then and asks again, and the run answers with fresh
material, re-acquired if it lapsed, so a rollout that outlives one token keeps
working. The socket lives as long as the run: the presented kubeconfig is
useless outside the target, and copying it out gives nobody a credential.

The cluster (server, CA, context) is never in the presented file. It is a dep
the consumer lists after it, `KUBECONFIG="$KUBECONFIG:$SRC_CLUSTER"`; kubectl
reads every file in the list and merges them.

## Credentials

### `heph.k8s.exec_credential`

**`heph.k8s.exec_credential(user)`** is a presentation, not a source: put it
in a credential's `present`. It is for clusters with no vendor exec plugin
(generic OIDC, Rancher, on-prem), and the credential must yield a token. It
names the `k8s.kubernetes` presenter and the kubeconfig user:

```python
{"helper": {"presenter": "k8s.kubernetes", "user": "<user>"}}
```

heph writes the users-only kubeconfig for each consumer, with this user's
`exec` calling back into heph, and puts its path in `KUBECONFIG` (see
[What the target sees](#what-the-target-sees)). The `user` is claimed: every
source of one credential presents the same `user`, and two credentials of one
target cannot present one.

The cluster (server, CA, the context naming `<user>`) is not a credential. It
stays an artifact the consumer lists after the presented file,
`KUBECONFIG="$KUBECONFIG:$SRC_CLUSTER" kubectl ...`, and kubectl merges the
two.

### The `k8s.kubernetes` presenter

| Presenter | How it is presented | Wire shape |
|---|---|---|
| `k8s.kubernetes` | with a `user` (`exec_credential`): one users-only kubeconfig per target, merged across its credentials, named by `KUBECONFIG`. With none (`helper = "k8s.kubernetes"`): heph writes no document, and the author templates the kubeconfig and places the argv with `${helper:command}` and `${helper:args}` | the client-go `ExecCredential` object |

`user` is the only key it reads.

Before presenters were named, this was the `"kubernetes"` dialect; a helper
now names `"k8s.kubernetes"`.

### GKE and EKS use no function

Their vendors' kubeconfigs already name an exec plugin
(`gke-gcloud-auth-plugin`, `aws eks get-token`). Produce that kubeconfig with
a target (`gcloud container clusters get-credentials`, `aws eks
update-kubeconfig`): it holds no secret, so it is an artifact (see
[Does the produced file hold a secret?](../CREDENTIALS.md#does-the-produced-file-hold-a-secret)).
Give the consumer the plugin's CLI as a tool and the gcp or aws credential in
`credentials`, and the vendor plugin reads that presentation.

Present the credential through a helper (`{"helper": {"presenter": "gcp",
"audience": …}}`, or the `aws_process` profile `heph.aws.sso_profile` presents
by default), and a deploy that outlives the material keeps working: the plugin
asks the helper again, and the host re-runs the CLI in the credential's kept
sandbox, with `HOME`, and answers with fresh material (D29). A token file
(`heph.gcp.token_env()`'s, or the subject token under
`heph.gcp.workload_identity(...)`'s file-sourced external account) does not
call back; heph rewrites it ahead of the material's expiry instead (see
[Refresh ahead](../CREDENTIALS.md#refresh-ahead-files-rewritten-before-they-expire)),
which a plugin sees when it reads the file again for its next token. An
environment variable is a snapshot and is never refreshed.

The `gcp` presentations need a source that yields `id_token` (see
[the `gcp` page](gcp.md#hephgcpworkload_identity)). On a laptop, present the
access token with `heph.gcp.token_env()`, and give the consumer `gcloud` as a
tool beside `gke-gcloud-auth-plugin`: the plugin asks gcloud, and gcloud reads
the presented token file.

```python
gcp = target(
    name    = "gcp",
    driver  = "auth.credential",
    sources = [
        heph.gh.actions_id_token(present = heph.gcp.workload_identity(audience = …, impersonate = …)),
        heph.gcp.access_token(tools = "//tools:gcloud", present = heph.gcp.token_env()),
    ],
)
# the deploy: tools = ["//tools:kubectl", "//tools:gcloud", "//tools:gke-gcloud-auth-plugin"]
```

The laptop half does not call back, but its token file is rewritten ahead of
the token's expiry for as long as the run lasts (see
[`heph.gcp.token_env`](gcp.md#hephgcptoken_env)). When kubectl's token lapses,
`gke-gcloud-auth-plugin` asks gcloud again, and gcloud reads the rewritten
file. `GOOGLE_OAUTH_ACCESS_TOKEN` is presented empty; under
`token_env(adc = False)` it is the token the target started with, and stays
it. The tests cover the pieces apart (gcloud reading the rewritten file
mid-run; the plugin reading the presented file once), not a rollout that
outlives a token through the real plugin. A runner that pins the file stops
the rewrite (see [Refresh ahead](../CREDENTIALS.md#refresh-ahead-files-rewritten-before-they-expire)).
A laptop deploy that should not depend on either can skip
`gke-gcloud-auth-plugin`: present the same `heph.gcp.access_token` through
`heph.k8s.exec_credential(user)`, named after the user in the cluster
kubeconfig, and list the presented kubeconfig first in `KUBECONFIG`. kubectl
then calls the heph helper, and the host re-runs gcloud in the kept sandbox
when the token lapses. That path relies on GKE accepting the access token as
a bearer, which is what `gke-gcloud-auth-plugin` itself hands kubectl; no
test here runs it against GKE.

What the real plugins need, as far as their sources say (O12; the tests run
fakes, not the vendors' binaries):

- `gke-gcloud-auth-plugin` asks `gcloud` for the token by default, and reads
  Application Default Credentials only with
  `--use_application_default_credentials`. So in the default mode the
  consumer carries `gcloud` as a tool too, and gcloud finds the presented
  external account through `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`. The plugin
  reads `CLOUDSDK_CONFIG` and `CLOUDSDK_ACTIVE_CONFIG_NAME` itself, but not
  `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`. With
  `--use_application_default_credentials` on a laptop, `heph.gcp.token_env()`
  (whose default is `adc = True`) is enough: ADC finds heph's document
  first and needs no gcloud (see
  [Laptop: Application Default Credentials](gcp.md#laptop-application-default-credentials)).
- Its token cache, `gke_gcloud_auth_plugin_cache`, is written beside the
  kubeconfig, best effort: a directory it cannot write is ignored, so the
  plugin needs no writable `HOME` for it. Whether gcloud itself needs one in a
  sandbox has not been checked.
- `aws eks get-token` signs with the SDK's credential chain, which runs the
  presented profile's `credential_process`.

`crates/bin-e2e/tests/credential_vendor.rs` runs both end to end, with fake
CLIs and the shipped `gcp` and `aws` plugins: the plugin's second call, made
after the first material lapsed, gets the material of the CLI's second run, in
the kept sandbox. It also runs the laptop GKE path, `heph.gcp.access_token`
with `heph.gcp.token_env(adc = False)` (the default's token file, without
its endpoint), where a fake gcloud honours
`CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` as the real one's `auth/access_token_file`
does.

## Recipes

### A cluster with no vendor plugin: OIDC in CI, a token on a laptop

For an on-prem, Rancher or generic-OIDC cluster. The credential yields a
token from whichever source applies, and `heph.k8s.exec_credential` presents
it to kubectl. The cluster's half of the kubeconfig is committed: it holds the
API server and its CA, both public.

<!-- tested (the presentation, the helper and the kind check; no real kubectl): crates/plugin-k8s/src/functions/tests.rs::exec_credential_renders_a_kubeconfig_kubectl_reads, crates/e2e/tests/credential.rs::the_kubernetes_helper_places_the_callback_in_the_authors_document, crates/e2e/tests/e2e/credential_kinds.rs::vendor_kind_matching ("oidc to kubernetes") -->
```python
# //auth/BUILD
onprem = target(
    name    = "onprem",
    driver  = "auth.credential",
    sources = [
        # GitHub Actions: the job's OIDC token. The API server trusts the
        # issuer https://token.actions.githubusercontent.com with this audience.
        heph.gh.actions_id_token(audience = "onprem-k8s"),
        # Laptop: a token the developer keeps in a file (a Rancher API token,
        # a service account token). The whole file is the token.
        heph.auth.file("~/.kube/onprem.token", kind = "bearer"),
    ],
    present = heph.k8s.exec_credential(user = "onprem-deployer"),
)
```

```yaml
# //k8s/onprem/cluster.yaml: committed; no secret in it
apiVersion: v1
kind: Config
clusters:
- name: onprem
  cluster:
    server: https://k8s.onprem.example.com:6443
    certificate-authority-data: LS0tLS1CRUdJTi…   # base64 of the cluster CA
contexts:
- name: onprem
  context:
    cluster: onprem
    user: onprem-deployer      # the `user` given to heph.k8s.exec_credential
current-context: onprem
```

```python
# //k8s/onprem/BUILD
target(
    name        = "pods",
    driver      = "bash",
    credentials = ["//auth:onprem"],
    tools       = ["//tools:kubectl"],
    deps        = {"cluster": [glob("cluster.yaml")]},
    run         = 'KUBECONFIG="$KUBECONFIG:$SRC_CLUSTER" kubectl get pods -A > $OUT',
    out         = "pods.txt",
    cache       = False,   # the cluster's live state
)
```

The context's `user` must be the name given to `exec_credential`: kubectl
finds the user in the presented file and the cluster in the committed one. On
another CI, `heph.auth.oidc("auth.generic")` reads the token the CI leaves in
`HEPH_OIDC_TOKEN` or `HEPH_OIDC_TOKEN_FILE`; a static token kept in a CI
secret is `heph.auth.env(["K8S_TOKEN"], kind = "bearer")`. Without `kind`, an
`env` source yields a field named after the variable (`k8s_token`), which the
presenter refuses (see [Troubleshooting](#troubleshooting)).

The API server must accept the token: for GitHub's, an OIDC authenticator
(`--oidc-issuer-url=https://token.actions.githubusercontent.com`,
`--oidc-client-id=onprem-k8s`, or the same in a structured
`AuthenticationConfiguration`) and RBAC for the identity it maps the `sub`
claim to. The job needs `permissions: { id-token: write }`, and
`heph.gh.*` needs the [`gh` plugin](gh.md#setup) in `plugins:`.

```sh
heph auth status                    # which source applies here
heph auth explain //auth:onprem     # each source, why it was skipped, which won, what it yields
heph run //k8s/onprem:pods
```

### Two clusters on one target

A target that talks to two clusters (promote an image from staging to prod,
compare two clusters' state) names both credentials. Each presents its own
user, and heph writes one kubeconfig holding both, so `KUBECONFIG` stays one
file. The committed clusters' file defines one context per cluster, each
naming its cluster's user, and the target picks one per command with
`--context`.

<!-- tested (the merged kubeconfig and the refusal; no real kubectl): crates/e2e/tests/credential.rs::two_kubernetes_credentials_share_one_kubeconfig, crates/e2e/tests/credential.rs::two_kubernetes_credentials_for_one_user_are_refused -->
```python
# //auth/BUILD
staging = target(
    name    = "staging",
    driver  = "auth.credential",
    sources = [heph.gh.actions_id_token(audience = "staging-k8s")],
    present = heph.k8s.exec_credential(user = "staging-deployer"),
)
prod = target(
    name    = "prod",
    driver  = "auth.credential",
    sources = [heph.gh.actions_id_token(audience = "prod-k8s")],
    present = heph.k8s.exec_credential(user = "prod-deployer"),
)
```

```yaml
# //k8s/clusters.yaml: committed; no secret in it
apiVersion: v1
kind: Config
clusters:
- name: staging
  cluster: {server: "https://k8s.staging.example.com:6443", certificate-authority-data: LS0t…}
- name: prod
  cluster: {server: "https://k8s.prod.example.com:6443", certificate-authority-data: LS0t…}
contexts:
- name: staging
  context: {cluster: staging, user: staging-deployer}
- name: prod
  context: {cluster: prod, user: prod-deployer}
```

```python
# //k8s/BUILD
target(
    name        = "promote",
    driver      = "bash",
    credentials = ["//auth:staging", "//auth:prod"],
    tools       = ["//tools:kubectl"],
    deps        = {"clusters": [glob("clusters.yaml")]},
    run         = 'export KUBECONFIG="$KUBECONFIG:$SRC_CLUSTERS"\n'
                  + "IMAGE=$(kubectl --context staging -n api get deploy/api -o jsonpath='{.spec.template.spec.containers[0].image}')\n"
                  + 'kubectl --context prod -n api set image deploy/api api="$IMAGE"',
    cache       = False,
)
```

The `user` names must differ: two credentials naming one user are refused,
naming both, before anything is acquired. The same works with two GKE or EKS
clusters whose users heph presents
([A vendor kubeconfig with heph's user first](#a-vendor-kubeconfig-with-hephs-user-first)):
name each `exec_credential` after its cluster's user, and list the presented
file first.

### GKE

`gcloud container clusters get-credentials` writes a kubeconfig whose user
runs `gke-gcloud-auth-plugin`. It holds no secret, so it is an ordinary output.
The deploy carries kubectl, gcloud and the plugin as tools; the plugin asks
gcloud for a token, and gcloud reads the gcp credential heph presents (see
[GKE and EKS use no function](#gke-and-eks-use-no-function) and
[the `gcp` page](gcp.md#credentials)).

<!-- tested (fake gcloud and plugin; the get-credentials target is not): crates/bin-e2e/tests/credential_vendor.rs::gke_option_b_with_fake_gcloud_and_plugin (the CI half, refreshed mid-run), ::gke_option_b_with_access_token_and_token_env (the laptop half) -->
```python
# //auth/BUILD
WIF = "//iam.googleapis.com/projects/123456789/locations/global/workloadIdentityPools/github/providers/github"

gcp = target(
    name    = "gcp",
    driver  = "auth.credential",
    sources = [
        # GitHub Actions: workload identity federation through a helper, so a
        # long rollout gets fresh tokens.
        heph.gh.actions_id_token(
            audience = "https:" + WIF,
            present  = {"helper": {"presenter": "gcp", "audience": WIF,
                                   "impersonate": "deployer@acme-prod.iam.gserviceaccount.com"}},
        ),
        # Laptop: the developer's gcloud login, as a token file gcloud reads.
        heph.gcp.access_token(tools = "//tools:gcloud", present = heph.gcp.token_env()),
    ],
)

# //k8s/prod/BUILD
target(
    name        = "kubeconfig",
    driver      = "bash",
    credentials = ["//auth:gcp"],
    tools       = ["//tools:gcloud", "//tools:gke-gcloud-auth-plugin"],
    out         = "kubeconfig",
    # get-credentials writes to the file KUBECONFIG names.
    run         = "KUBECONFIG=$OUT gcloud container clusters get-credentials prod"
                  + " --region europe-west1 --project acme-prod",
    # The endpoint and CA are the cluster's live state.
    cache       = {"max_age_local": "24h"},
)

target(
    name        = "deploy",
    driver      = "bash",
    credentials = ["//auth:gcp"],
    tools       = ["//tools:kubectl", "//tools:gcloud", "//tools:gke-gcloud-auth-plugin"],
    deps        = {"kubeconfig": ":kubeconfig", "manifests": [glob("manifests/*.yaml")]},
    run         = "kubectl --kubeconfig $SRC_KUBECONFIG apply -f manifests/",
    cache       = False,
)
```

The laptop half's token file is rewritten ahead of expiry, and the plugin
reads it again through gcloud (see [GKE and EKS use no function](#gke-and-eks-use-no-function));
a deploy whose runner pins presented files goes through
[A vendor kubeconfig with heph's user first](#a-vendor-kubeconfig-with-hephs-user-first)
instead. The tests run each half on its own, not this chain of the two.

```sh
heph auth login //auth:gcp          # on the laptop: runs `gcloud auth login` from //tools:gcloud
heph run //k8s/prod:deploy
```

### EKS

`aws eks update-kubeconfig` writes a kubeconfig whose user runs `aws eks
get-token`, which signs with the presented AWS profile. The recipe is on the
aws page: [EKS with kubectl](aws.md#eks-with-kubectl). The credential is the
aws page's [`//auth:aws`](aws.md#one-credential-sso-on-a-laptop-oidc-on-github-actions),
and `get-token` names no profile unless `update-kubeconfig` was given
`--profile`, so it uses `[default]`: a target's one AWS credential is. A
target with several needs `default = True` on that one.

The same kubeconfig can be written by hand and committed instead, so no target
calls the AWS API to produce it (the CA is `aws eks describe-cluster --name
prod --query cluster.certificateAuthority.data --output text`):

<!-- tested (get-token through the presented profile, refreshed mid-run; fake aws): crates/bin-e2e/tests/credential_vendor.rs::eks_option_b_with_fake_aws_and_plugin -->
```yaml
# //k8s/eks/kubeconfig.yaml: committed; no secret in it
apiVersion: v1
kind: Config
clusters:
- name: prod
  cluster:
    server: https://ABCDEF0123456789.gr7.eu-west-1.eks.amazonaws.com
    certificate-authority-data: LS0tLS1CRUdJTi…
users:
- name: prod
  user:
    exec:
      apiVersion: client.authentication.k8s.io/v1beta1
      command: aws          # //tools:aws, from the consumer's tools
      args: ["eks", "get-token", "--cluster-name", "prod", "--region", "eu-west-1", "--output", "json"]
      interactiveMode: Never
contexts:
- name: prod
  context: {cluster: prod, user: prod}
current-context: prod
```

```python
# //k8s/eks/BUILD
target(
    name        = "deploy",
    driver      = "bash",
    credentials = ["//auth:aws"],
    tools       = ["//tools:aws", "//tools:kubectl"],
    deps        = {"kubeconfig": [glob("kubeconfig.yaml")], "manifests": [glob("manifests/*.yaml")]},
    run         = "kubectl --kubeconfig $SRC_KUBECONFIG apply -f manifests/",
    cache       = False,
)
```

Through `heph.aws.process` (the `sso_profile` default) `get-token` re-runs the
helper when the keys lapse, so a long rollout keeps working.

### A vendor kubeconfig with heph's user first

kubectl merges the files in `KUBECONFIG` in order, and **the first file to
define a name wins**. A presented kubeconfig listed first therefore replaces
the user of the same name in any kubeconfig after it, a vendor's included,
while the cluster and context still come from the later file.

The use: a laptop GKE deploy without `gke-gcloud-auth-plugin`, or whose
runner pins presented files, so that refresh ahead cannot rewrite the token
file (the presented kubeconfig holds no token, so pinning it costs nothing). Present
`heph.gcp.access_token` through `exec_credential`, named after the user
`get-credentials` writes (`gke_<project>_<location>_<cluster>`). kubectl then
calls heph's helper instead of `gke-gcloud-auth-plugin`, and the run re-runs
gcloud in the credential's kept sandbox when the token lapses.

<!-- untested: no test runs this path against kubectl or GKE -->
```python
# //auth/BUILD
gke_user = target(
    name    = "gke-user",
    driver  = "auth.credential",
    sources = [heph.gcp.access_token(tools = "//tools:gcloud")],
    present = heph.k8s.exec_credential(user = "gke_acme-prod_europe-west1_prod"),
)

# //k8s/prod/BUILD: `:kubeconfig` is the GKE recipe's
target(
    name        = "rollout",
    driver      = "bash",
    credentials = ["//auth:gke-user"],
    tools       = ["//tools:kubectl"],   # no gcloud plugin: the user is heph's
    deps        = {"kubeconfig": ":kubeconfig"},
    run         = 'KUBECONFIG="$KUBECONFIG:$SRC_KUBECONFIG" kubectl rollout status deploy/api --timeout=2h',
    cache       = False,
)
```

It relies on GKE accepting gcloud's access token as a bearer, which is what
`gke-gcloud-auth-plugin` itself hands kubectl. The same order overrides any
other kubeconfig's user: name the presented user after the one to replace,
and list the presented file first. Listed last, it changes nothing that an
earlier file already defines.

### Deploy targets: `kubectl apply` and `helm upgrade`

```python
# //k8s/onprem/BUILD (the cluster and credential of the first recipe)
target(
    name        = "apply",
    driver      = "bash",
    credentials = ["//auth:onprem"],
    tools       = ["//tools:kubectl"],
    deps        = {"cluster": [glob("cluster.yaml")], "manifests": [glob("manifests/*.yaml")]},
    run         = 'KUBECONFIG="$KUBECONFIG:$SRC_CLUSTER" kubectl apply --server-side -f manifests/',
    cache       = False,
)

target(
    name        = "helm-upgrade",
    driver      = "bash",
    credentials = ["//auth:onprem"],
    tools       = ["//tools:helm"],
    deps        = {"cluster": [glob("cluster.yaml")], "chart": [glob("chart/**")]},
    run         = 'KUBECONFIG="$KUBECONFIG:$SRC_CLUSTER" helm upgrade --install api ./chart'
                  + " --namespace api --create-namespace --wait --timeout 10m",
    timeout     = "15m",
    cache       = False,
)
```

`cache = False` on every deploy, because its result is a change to the
cluster, not a file:

- A cache hit skips the run. With the manifests unchanged, a cached apply
  would report success without touching a cluster that drifted, was rolled
  back, or was never deployed to from this machine's cache.
- Nothing about a credential reaches a cache key. The same target run as a
  staging identity and as a production one has one key, so a cached result
  for one would stand for the other.

helm reads `KUBECONFIG` as kubectl does, list included. For a kustomize
overlay, `kubectl apply -k overlays/prod` needs no other tool; `//tools:kustomize`
is for `kustomize build` with a newer kustomize than kubectl embeds.

## Troubleshooting

- `heph auth status` says which credentials apply here; `heph auth explain
  //auth:onprem` prints the chain: each source, why it was skipped, which won,
  and what it yields against what `k8s.kubernetes` accepts.
  `heph tool plugin list` shows whether `k8s` (and `gcp`, `aws`, `gh`) loaded.
- The plugin is not configured, in a BUILD file calling the function:

  ```
  auth/BUILD:…: heph.k8s.exec_credential: no plugin named "k8s"; plugins with functions: ….
  A plugin's functions exist once the workspace configures it: add its entry to `plugins:` in
  `.hephconfig`. See `heph inspect functions`
  ```

  or, for a hand-written `{"helper": "k8s.kubernetes", …}`, at the consumer:
  `` credential //auth:onprem presents through `k8s.kubernetes`, the `k8s` plugin's presenter, and this workspace does not configure the `k8s` plugin: add its entry (`path:` or `url:` of its manifest) to `plugins:` in `.hephconfig` ``.
  Nothing is acquired first.
  <!-- tested: crates/e2e/tests/e2e/credential_presenter.rs::a_presentation_whose_plugin_is_not_configured_is_refused_naming_it -->
- `` a `kubernetes` helper with no `user` writes no document of its own, so nothing calls back into heph unless the kubeconfig you present places it — name the kubeconfig user (`heph.k8s.exec_credential(user = …)`), or put `${helper:command}` and `${helper:args}` in the `exec` stanza of the user you present ``:
  a hand-written presentation names the helper but no `user`, and no file or
  variable places the callback. Use `heph.k8s.exec_credential`, which names
  the user.
  <!-- tested: crates/plugin-k8s/src/tests.rs::the_check_needs_the_callback_placed -->
- `` presenter `k8s.kubernetes` reads only `user`, but the helper names `audience` ``:
  the helper is `"k8s.kubernetes"` (a string), or `{"presenter":
  "k8s.kubernetes", "user": …}` with no other key. An `audience` or `hosts` is
  another presenter's.
  <!-- tested: crates/plugin-k8s/src/tests.rs::the_check_refuses_a_bad_config -->
- `` //app:deploy declares both //auth:ci and //auth:dev, and both present the kubeconfig user `deployer` — kubectl takes the first file's user of a name, so one identity would silently lose: give one of them another `user` ``:
  two credentials of one target name one `user`. Rename one, and its context
  in the clusters' file.
  <!-- tested: crates/e2e/tests/credential.rs::two_kubernetes_credentials_for_one_user_are_refused -->
- `` credential //auth:onprem: source 2 (env(K8S_TOKEN)) yields no single kind (fields: k8s_token), but `k8s.kubernetes` needs `token` (spelled token or id_token or value); it accepts … ``:
  the source yields no token. Give it `kind = "bearer"`, or a field map naming
  `token`.
- `` heph.k8s.exec_credential: `user` must not be empty ``, at evaluation.
  <!-- tested: crates/plugin-k8s/src/functions/tests.rs::bad_arguments_are_refused_naming_the_function -->
- From kubectl, `getting credentials: exec: executable gke-gcloud-auth-plugin not found`
  (or `aws`, or `gcloud` from inside the plugin), followed by `It looks like you
  are trying to use a client-go credential plugin that is not installed.`: the
  kubeconfig's exec plugin is not among the consumer's `tools`. The host's
  `PATH` is not the target's.
- From kubectl, `getting credentials: exec: executable /…/heph failed with exit code 1`:
  heph's helper failed, and the line it printed above it, `heph auth helper
  (k8s.kubernetes): …`, says why. A kubeconfig used after its target ended
  (copied out, or by a process left running) reaches no run: it works only
  inside the target that presented it.
- `` Error from server (Forbidden): … User "system:anonymous" cannot … ``: kubectl
  sent no credential. The context's `user` names no user in any file of
  `KUBECONFIG`, usually a name that differs from `exec_credential`'s `user`, or
  the presented file is missing from the list.
- `error: You must be logged in to the server (Unauthorized)`: kubectl sent a
  token and the API server refused it. For an OIDC token, check the issuer and
  audience the server trusts against the token's. For GKE through
  `heph.gcp.token_env()` mid-run, the token file was not rewritten: a
  `credential_refresh` event (`snapshot_only`, `failed`, `cannot_refresh`) in
  the run's events says why (a runner that pins the file, a failed source; see
  [A vendor kubeconfig with heph's user first](#a-vendor-kubeconfig-with-hephs-user-first)).
- `The config profile (heph:no-default) could not be found`, from `aws eks
  get-token`: the target has several AWS credentials and none is
  `[default]`. Add `default = True` to one, or `--profile` to
  `update-kubeconfig` (see
  [the aws page](aws.md#troubleshooting)).
