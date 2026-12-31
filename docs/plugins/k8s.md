# The `k8s` plugin

The `k8s` plugin holds what heph knows about Kubernetes client credentials:

- The `k8s.kubernetes` presenter answers with the client-go `ExecCredential` that
  a kubeconfig's `exec` plugin returns.
- The BUILD function `heph.k8s.exec_credential` is a presentation. It gives
  kubectl a kubeconfig whose user calls back into heph.

The plugin is for clusters with no vendor exec plugin. GKE and EKS use the
plugins of their vendors (see [below](#gke-and-eks-use-no-function)). The
credential model is in [docs/CREDENTIALS.md](../CREDENTIALS.md).

## Setup

The plugin ships as its own cdylib, `plugin-k8s`. A workspace needs it if it
calls `heph.k8s.exec_credential`, or presents through a `helper` that names
`"k8s.kubernetes"`. Such a workspace adds the plugin's manifest to `plugins:` in
`.hephconfig`:

```yaml
plugins:
  - url: https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/plugin-k8s.json
    checksum: sha256:…   # pins the manifest; the manifest pins the cdylib
```

The plugin is not built into heph. `<version>` is a heph release. The `checksum`
is the content of the `plugin-k8s.json.sha256` asset, which that release
publishes beside the manifest. For a local build, write `path:` to its manifest
instead of `url:`.

`heph tool plugin list` lists the plugin once it loads, with
`heph.k8s.exec_credential`. `heph inspect functions` prints the function's
documentation. A GKE or EKS workspace that never calls `heph.k8s.*` needs the
`gcp` or `aws` plugin instead, not this one (see
[GKE and EKS use no function](#gke-and-eks-use-no-function)).

Without the plugin, heph refuses:

- a BUILD file that calls `heph.k8s.*`, at evaluation
- a consumer of a credential that presents through `k8s.kubernetes`, before
  anything is acquired (see
  [What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins))

`kubectl` comes from a tool target the consumer lists (`//tools:kubectl`
below), never from the host.

### Tool targets

The builtin `nix` driver gives the same pinned CLIs on all three platforms (it
needs `nix` on the host). heph copies `packages` into the nix expression as
written. So a package with extra components is one entry in parentheses:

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

Each target has one output per program, with the name of the program. `tools`
names that output. `gke-gcloud-auth-plugin` runs `gcloud` from `PATH`, so a GKE
consumer lists both. [The `aws` page](aws.md#the-aws-tool-target) declares
`//tools:aws`.

Other ways:

- **The CLI already on heph's `PATH`** (a devenv shell, Homebrew). Write
  `tools = ["//@heph/bin:kubectl"]`, which is heph's target for a program of the
  host. Nothing is pinned: each machine runs the version it has.
- **A download.** kubectl is one static binary per platform
  (`https://dl.k8s.io/release/<version>/bin/<os>/<arch>/kubectl`). So one fetch
  per platform works too (see the `heph.core.matrix` pattern in
  [docs/GH_RELEASES.md](../GH_RELEASES.md)). gcloud is an SDK tree, not one
  binary, so use `nix` for it.

## What the target sees

| Presentation | Environment | Files (`0600`, deleted with the sandbox) |
|---|---|---|
| `heph.k8s.exec_credential(user)` | `KUBECONFIG`: the file's path, one per target | `kubernetes/kubeconfig`, which heph generates. It is a `Config` that holds only `users`, one per `exec_credential` credential of the target. Each user's `exec` runs `<heph> __auth-helper k8s.kubernetes --socket <run socket> --token <t>` for its own credential |
| a vendor kubeconfig (GKE, EKS) | what the `gcp` or `aws` presentation sets (see [gcp](gcp.md#credentials), [aws](aws.md#what-the-target-sees)) | none from this plugin: the kubeconfig is a dep, an ordinary output |

The command is the absolute path of the running `heph`. The file is JSON,
which kubectl reads as it reads YAML. So every name and argument is a quoted
string, whatever it holds. `cat "$KUBECONFIG"` inside the target shows the users
in the file:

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
`KUBECONFIG`. heph merges every credential's user into this file, in name order.
Each `exec` calls back for its own credential.

heph refuses, when it parses the target, two of its credentials that name one
`user`. The error names both credentials and the user. kubectl takes the first
definition of a name, so it would silently ignore one identity (see
[Two clusters on one target](#two-clusters-on-one-target)).

<!-- tested: crates/e2e/tests/credential.rs::two_kubernetes_credentials_share_one_kubeconfig, crates/e2e/tests/credential.rs::two_kubernetes_credentials_for_one_user_are_refused, crates/plugin-k8s/src/tests.rs::two_credentials_merge_into_one_kubeconfig -->



Each time kubectl (or helm, or any client-go program) needs a token, it runs
that argv. The helper only asks the run that started the target, over its
socket. It prints the answer, a client-go `ExecCredential`:

```json
{"apiVersion":"client.authentication.k8s.io/v1beta1","kind":"ExecCredential","status":{"token":"…","expirationTimestamp":"2026-12-14T10:00:00Z"}}
```

`expirationTimestamp` is there only when the material has an expiry. kubectl
keeps the token until then and asks again. The run answers with fresh material,
and acquires it again if it expired. So a rollout that takes longer than the life
of one token keeps working.

The socket exists only as long as the run. So the presented kubeconfig does not
work outside the target, and a copy of it gives nobody a credential.

The cluster (server, CA, context) is never in the presented file. It is a dep
that the consumer lists after it, `KUBECONFIG="$KUBECONFIG:$SRC_CLUSTER"`.
kubectl reads every file in the list and merges them.

## Credentials

### `heph.k8s.exec_credential`

**`heph.k8s.exec_credential(user)`** is a presentation, not a source, so put it
in a credential's `present`. It is for clusters with no vendor exec plugin
(generic OIDC, Rancher, on-prem). The credential must yield a token. The function
names the `k8s.kubernetes` presenter and the kubeconfig user:

```python
{"helper": {"presenter": "k8s.kubernetes", "user": "<user>"}}
```

For each consumer, heph writes the kubeconfig that holds only users. This user's
`exec` calls back into heph. heph puts the path of the file in `KUBECONFIG` (see
[What the target sees](#what-the-target-sees)). Every source of one credential
must present the same `user`. Two credentials of one target cannot present the
same `user`.

The cluster (server, CA, and the context that names `<user>`) is not a
credential. It stays an artifact that the consumer lists after the presented
file, `KUBECONFIG="$KUBECONFIG:$SRC_CLUSTER" kubectl ...`. kubectl merges the
two.

### The `k8s.kubernetes` presenter

| Presenter | How it is presented | Wire shape |
|---|---|---|
| `k8s.kubernetes` | With a `user` (`exec_credential`): one kubeconfig per target that holds only users, merged across its credentials. `KUBECONFIG` names it. Without a `user` (`helper = "k8s.kubernetes"`): heph writes no document. The author writes the kubeconfig as a template, and places the argv with `${helper:command}` and `${helper:args}` | the client-go `ExecCredential` object |

`user` is the only key it reads.

A helper names it `"k8s.kubernetes"`. Older heph versions called it the
`"kubernetes"` dialect.

### GKE and EKS use no function

The kubeconfigs of these vendors already name an exec plugin
(`gke-gcloud-auth-plugin`, `aws eks get-token`). Produce that kubeconfig with a
target (`gcloud container clusters get-credentials`,
`aws eks update-kubeconfig`). It holds no secret, so it is an artifact (see
[Does the produced file hold a secret?](../CREDENTIALS.md#does-the-produced-file-hold-a-secret)).
Give the consumer the plugin's CLI as a tool, and the gcp or aws credential in
`credentials`. The vendor plugin reads that presentation.

What happens when the material expires during a deploy depends on the
presentation:

- **A helper** gives fresh material, so the deploy keeps working. A helper is
  `{"helper": {"presenter": "gcp", "audience": …}}`, or the `heph.aws.process`
  profile that `heph.aws.sso_profile` presents by default. The plugin asks the
  helper again. The host runs the source's CLI again, in the sandbox it kept for
  the credential, with `HOME`, and answers with the new material.
- **A token file** does not call back. heph rewrites it before the material
  expires (see
  [Refresh ahead](../CREDENTIALS.md#refresh-ahead-files-rewritten-before-they-expire)).
  A plugin sees the new token when it reads the file again for its next token.
  Such a file is the one of `heph.gcp.token_env()`, or the subject token in the
  file-sourced external account of `heph.gcp.workload_identity(...)`.
- **An environment variable** is a snapshot. heph never refreshes it.

The `gcp` presentations need a source that yields `id_token` (see
[the `gcp` page](gcp.md#hephgcpworkload_identity)). On a laptop, present the
access token with `heph.gcp.token_env()`. Give the consumer `gcloud` as a tool
beside `gke-gcloud-auth-plugin`. The plugin asks gcloud, and gcloud reads the
presented token file.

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

The laptop source's presentation does not call back. heph rewrites its token file
before the token expires, for as long as the run lasts (see
[`heph.gcp.token_env`](gcp.md#hephgcptoken_env)). When kubectl's token expires,
`gke-gcloud-auth-plugin` asks gcloud again, and gcloud reads the rewritten file.
A runner that pins the file stops the rewrite (see
[Refresh ahead](../CREDENTIALS.md#refresh-ahead-files-rewritten-before-they-expire)).

heph presents `GOOGLE_OAUTH_ACCESS_TOKEN` empty. Under `token_env(adc = False)`,
it is the token the target started with, and it does not change.

The tests cover the pieces separately: gcloud reads the rewritten file during a
run, and the plugin reads the presented file once. No test covers a rollout that
takes longer than the life of a token through the real plugin.

A laptop deploy that must not depend on the rewrite or on the plugin can work
without `gke-gcloud-auth-plugin`:

1. Present the same `heph.gcp.access_token` through
   `heph.k8s.exec_credential(user)`. Use the name of the user in the cluster
   kubeconfig.
2. List the presented kubeconfig first in `KUBECONFIG`.

kubectl then calls the heph helper. When the token expires, the host runs gcloud
again in the kept sandbox. This works only if GKE accepts the access token as a
bearer. `gke-gcloud-auth-plugin` itself gives kubectl that same token. No test
here runs this against GKE.

The list below says what the real plugins need, according to their source code.
Nobody has confirmed it with the vendors' binaries, because the tests run fakes.

- `gke-gcloud-auth-plugin` asks `gcloud` for the token by default. It reads
  Application Default Credentials (ADC) only with
  `--use_application_default_credentials`.
  - In the default mode, the consumer needs `gcloud` as a tool too. gcloud finds
    the presented external account through
    `CLOUDSDK_AUTH_CREDENTIAL_FILE_OVERRIDE`. The plugin itself reads
    `CLOUDSDK_CONFIG` and `CLOUDSDK_ACTIVE_CONFIG_NAME`, but not
    `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`.
  - With `--use_application_default_credentials` on a laptop,
    `heph.gcp.token_env()` is enough (its default is `adc = True`). ADC finds
    heph's document first and needs no gcloud (see
    [Laptop: Application Default Credentials](gcp.md#laptop-application-default-credentials)).
- `gke-gcloud-auth-plugin` tries to write its token cache,
  `gke_gcloud_auth_plugin_cache`, beside the kubeconfig. It ignores a directory
  it cannot write, so it needs no writable `HOME` for the cache. Nobody has
  checked whether gcloud itself needs a writable `HOME` in a sandbox.
- `aws eks get-token` signs with the SDK's credential chain, which runs the
  presented profile's `credential_process`.

`crates/bin-e2e/tests/credential_vendor.rs` runs both plugins end to end, with
fake CLIs and the shipped `gcp` and `aws` plugins. The plugin makes its second
call after the first material expired. It gets the material of the CLI's second
run, in the kept sandbox.

The same file also runs the laptop path for GKE: `heph.gcp.access_token` with
`heph.gcp.token_env(adc = False)`. That form has the token file of the default,
without its endpoint. A fake gcloud reads `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`, as
the real one does through its `auth/access_token_file` property.

## Recipes

### A cluster with no vendor plugin: OIDC in CI, a token on a laptop

This recipe is for an on-prem, Rancher or generic-OIDC cluster. The credential
yields a token from the first source that applies, and `heph.k8s.exec_credential`
presents it to kubectl. The cluster's part of the kubeconfig is committed. It
holds the API server and its CA, which are both public.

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

The context's `user` must be the name given to `exec_credential`. kubectl finds
the user in the presented file and the cluster in the committed one.

On another CI, there are two other sources:

- `heph.auth.oidc("auth.generic")` reads the token that the CI puts in
  `HEPH_OIDC_TOKEN` or `HEPH_OIDC_TOKEN_FILE`.
- `heph.auth.env(["K8S_TOKEN"], kind = "bearer")` reads a static token from a CI
  secret. Without `kind`, an `env` source yields a field with the name of the
  variable (`k8s_token`), which the presenter refuses (see
  [Troubleshooting](#troubleshooting)).

The API server must accept the token. For GitHub's token, that takes:

- An OIDC authenticator:
  `--oidc-issuer-url=https://token.actions.githubusercontent.com` and
  `--oidc-client-id=onprem-k8s`, or the same in a structured
  `AuthenticationConfiguration`.
- RBAC for the identity to which the authenticator maps the `sub` claim.

The job needs `permissions: { id-token: write }`, and `heph.gh.*` needs the
[`gh` plugin](gh.md#setup) in `plugins:`.

```sh
heph auth status                    # which source applies here
heph auth explain //auth:onprem     # each source, why it was skipped, which won, what it yields
heph run //k8s/onprem:pods
```

### Two clusters on one target

A target can use two clusters, for example to promote an image from staging to
prod, or to compare the state of two clusters. It names both credentials. Each
presents its own user, and heph writes one kubeconfig that holds both users. The
committed clusters' file defines one context per cluster, and each context names
its cluster's user. The target chooses one per command with `--context`.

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

The `user` names must differ. heph refuses two credentials that name one user,
before anything is acquired, and the error names both.

The same works with two GKE or EKS clusters whose users heph presents
([A vendor kubeconfig with heph's user first](#a-vendor-kubeconfig-with-hephs-user-first)).
Give each `exec_credential` the name of its cluster's user, and list the
presented file first.

### GKE

`gcloud container clusters get-credentials` writes a kubeconfig whose user
runs `gke-gcloud-auth-plugin`. It holds no secret, so it is an ordinary output.
The deploy has kubectl, gcloud and the plugin as tools. The plugin asks gcloud
for a token, and gcloud reads the gcp credential that heph presents (see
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

On a laptop, heph rewrites the token file before it expires, and the plugin reads
it again through gcloud (see
[GKE and EKS use no function](#gke-and-eks-use-no-function)). If the deploy's
runner pins presented files, use
[A vendor kubeconfig with heph's user first](#a-vendor-kubeconfig-with-hephs-user-first)
instead. The tests run each source on its own, not this chain of the two.

```sh
heph auth login //auth:gcp          # on the laptop: runs `gcloud auth login` from //tools:gcloud
heph run //k8s/prod:deploy
```

### EKS

`aws eks update-kubeconfig` writes a kubeconfig whose user runs
`aws eks get-token`, which signs with the presented AWS profile. The recipe is on
the aws page: [EKS with kubectl](aws.md#eks-with-kubectl). The credential is the
aws page's [`//auth:aws`](aws.md#one-credential-sso-on-a-laptop-oidc-on-github-actions).

`get-token` names no profile unless you gave `--profile` to `update-kubeconfig`.
So it uses `[default]`. If a target has one AWS credential, that credential is
`[default]`. A target with several needs `default = True` on the one to use.

You can also write the same kubeconfig by hand and commit it. Then no target
calls the AWS API to produce it. This command prints the CA:
`aws eks describe-cluster --name prod --query cluster.certificateAuthority.data --output text`.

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

With `heph.aws.process` (the default of `sso_profile`), `get-token` runs the
helper again when the keys expire. So a long rollout keeps working.

### A vendor kubeconfig with heph's user first

kubectl merges the files in `KUBECONFIG` in order, and **the first file to
define a name wins**. So a presented kubeconfig that is first in the list
replaces the user of the same name in any later kubeconfig, a vendor's included.
The cluster and the context still come from the later file.

This is useful for a laptop GKE deploy in two cases:

- The deploy has no `gke-gcloud-auth-plugin`.
- The runner pins presented files, so refresh ahead cannot rewrite the token
  file. The presented kubeconfig holds no token, so pinning it does no harm.

Present `heph.gcp.access_token` through `exec_credential`. Use the name of the
user that `get-credentials` writes (`gke_<project>_<location>_<cluster>`).
kubectl then calls heph's helper instead of `gke-gcloud-auth-plugin`. When the
token expires, the run starts gcloud again in the credential's kept sandbox.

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

This works only if GKE accepts gcloud's access token as a bearer.
`gke-gcloud-auth-plugin` itself gives kubectl that same token.

The same order replaces the user of any other kubeconfig. Give the presented user
the name of the user to replace, and list the presented file first. If it is
last, it changes nothing that an earlier file already defines.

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

Set `cache = False` on every deploy, because its result is a change to the
cluster, not a file:

- A cache hit skips the run. With the same manifests, a cached apply would report
  success and change nothing in the cluster. But the cluster may have drifted, or
  been rolled back, or this machine's cache may never have deployed to it.
- Nothing about a credential reaches a cache key. The same target has one key,
  whether it runs as a staging identity or as a production one. So heph would use
  a cached result of one for the other.

helm reads `KUBECONFIG` as kubectl does, and accepts a list too. For a kustomize
overlay, `kubectl apply -k overlays/prod` needs no other tool. Use
`//tools:kustomize` for `kustomize build`, when you need a newer kustomize than
the one in kubectl.

## Troubleshooting

- `heph auth status` says which credentials apply here.
- `heph auth explain //auth:onprem` prints the chain: each source, why heph
  skipped it, and which source heph chose. It also prints what that source yields
  and what `k8s.kubernetes` accepts.
- `heph tool plugin list` shows whether `k8s` (and `gcp`, `aws`, `gh`) loaded.
- The plugin is not configured, in a BUILD file that calls the function:

  ```
  auth/BUILD:…: heph.k8s.exec_credential: no plugin named "k8s"; plugins with functions: ….
  A plugin's functions exist once the workspace configures it: add its entry to `plugins:` in
  `.hephconfig`. See `heph inspect functions`
  ```

  or, for a hand-written `{"helper": "k8s.kubernetes", …}`, at the consumer:
  `` credential //auth:onprem presents through `k8s.kubernetes`, the `k8s` plugin's presenter, and this workspace does not configure the `k8s` plugin: add its entry (`path:` or `url:` of its manifest) to `plugins:` in `.hephconfig` ``.
  heph acquires nothing before this error.
  <!-- tested: crates/e2e/tests/e2e/credential_presenter.rs::a_presentation_whose_plugin_is_not_configured_is_refused_naming_it -->
- `` a `kubernetes` helper with no `user` writes no document of its own, so nothing calls back into heph unless the kubeconfig you present places it — name the kubeconfig user (`heph.k8s.exec_credential(user = …)`), or put `${helper:command}` and `${helper:args}` in the `exec` stanza of the user you present ``:
  a hand-written presentation names the helper but no `user`, and no file or
  variable places the callback. Use `heph.k8s.exec_credential`, which names
  the user.
  <!-- tested: crates/plugin-k8s/src/tests.rs::the_check_needs_the_callback_placed -->
- `` presenter `k8s.kubernetes` reads only `user`, but the helper names `audience` ``:
  the helper is `"k8s.kubernetes"` (a string), or
  `{"presenter": "k8s.kubernetes", "user": …}` with no other key. An `audience`
  or `hosts` belongs to another presenter.
  <!-- tested: crates/plugin-k8s/src/tests.rs::the_check_refuses_a_bad_config -->
- `` //app:deploy declares both //auth:ci and //auth:dev, and both present the kubeconfig user `deployer` — kubectl takes the first file's user of a name, so one identity would silently lose: give one of them another `user` ``:
  two credentials of one target name one `user`. Rename one, and its context
  in the clusters' file.
  <!-- tested: crates/e2e/tests/credential.rs::two_kubernetes_credentials_for_one_user_are_refused -->
- `` credential //auth:onprem: source 2 (env(K8S_TOKEN)) yields no single kind (fields: k8s_token), but `k8s.kubernetes` needs `token` (spelled token or id_token or value); it accepts … ``:
  the source yields no token. Give it `kind = "bearer"`, or a field map that
  names `token`.
- `` heph.k8s.exec_credential: `user` must not be empty ``, at evaluation.
  <!-- tested: crates/plugin-k8s/src/functions/tests.rs::bad_arguments_are_refused_naming_the_function -->
- From kubectl, `getting credentials: exec: executable gke-gcloud-auth-plugin not found`
  (or `aws`, or `gcloud` from inside the plugin), followed by `It looks like you
  are trying to use a client-go credential plugin that is not installed.`: the
  kubeconfig's exec plugin is not among the consumer's `tools`. The host's
  `PATH` is not the target's.
- From kubectl, `getting credentials: exec: executable /…/heph failed with exit code 1`:
  heph's helper failed. The line it printed above this error,
  `heph auth helper (k8s.kubernetes): …`, says why. A kubeconfig works only
  inside the target that presented it. After the target ended, a copy of the file
  or a process left running reaches no run.
- `` Error from server (Forbidden): … User "system:anonymous" cannot … ``: kubectl
  sent no credential, because the context's `user` names no user in any file of
  `KUBECONFIG`. Usually the name differs from `exec_credential`'s `user`, or the
  presented file is missing from the list.
- `error: You must be logged in to the server (Unauthorized)`: kubectl sent a
  token and the API server refused it.
  - For an OIDC token, compare the issuer and audience that the server trusts
    with those of the token.
  - For GKE through `heph.gcp.token_env()`, during a run: heph did not rewrite
    the token file. A `credential_refresh` event (`snapshot_only`, `failed`,
    `cannot_refresh`) in the run's events says why. For example, a runner pins the
    file, or a source failed (see
    [A vendor kubeconfig with heph's user first](#a-vendor-kubeconfig-with-hephs-user-first)).
- `The config profile (heph:no-default) could not be found`, from
  `aws eks get-token`: the target has several AWS credentials and none is
  `[default]`. Add `default = True` to one, or `--profile` to
  `update-kubeconfig` (see
  [the aws page](aws.md#troubleshooting)).
