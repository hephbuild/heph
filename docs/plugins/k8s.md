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
  - url: https://…/heph-k8s-plugin.json   # or `path:` to a local manifest
```

Without it, a BUILD file calling `heph.k8s.*` is refused at evaluation, and a
consumer of a credential presenting through `k8s.kubernetes` is refused before
anything is acquired (see [What to list in `plugins:`](../CREDENTIALS.md#what-to-list-in-plugins)).

`kubectl` comes from a tool target the consumer lists (`//tools:kubectl`
below), never from the host.

<!-- TODO(D2): a worked `//tools:kubectl` tool target. -->

## Credentials

### `heph.k8s.exec_credential`

**`heph.k8s.exec_credential(user, env = "KUBECONFIG")`** is a presentation,
not a source: put it in a credential's `present`. It is for clusters with no
vendor exec plugin (generic OIDC, Rancher, on-prem), and the credential must
yield a token. It presents a kubeconfig holding only the user, whose `exec`
calls back into heph, and puts its path in `env`:

```python
{
    "helper": "k8s.kubernetes",
    "files":  {"kubeconfig": """apiVersion: v1
kind: Config
users:
- name: "<user>"
  user:
    exec:
      apiVersion: client.authentication.k8s.io/v1beta1
      command: ${helper:command}
      args: ${helper:args}
      interactiveMode: Never
"""},
    "env":    {"KUBECONFIG": "${file:kubeconfig}"},
}
```

The cluster (server, CA, the context naming `<user>`) is not a credential. It
stays an artifact the consumer lists after the presented file,
`KUBECONFIG="$KUBECONFIG:$SRC_CLUSTER" kubectl ...`, and kubectl merges the
two. The user's name is written as a quoted string, so any text is safe.

### The `k8s.kubernetes` presenter

| Presenter | How it is presented | Wire shape |
|---|---|---|
| `k8s.kubernetes` | heph writes no document: the author templates the kubeconfig and places the argv with `${helper:command}` and `${helper:args}` | the client-go `ExecCredential` object |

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
sandbox, with `HOME`, and answers with fresh material (D29). A snapshot
presentation (an environment variable, a token file,
`heph.gcp.workload_identity(...)`'s file-sourced external account) does not
refresh.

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

The laptop half is a **snapshot**: the token the target starts with is the
one it has (see [`heph.gcp.token_env`](gcp.md#hephgcptoken_env) for how long
that is). A rollout that outlives it fails with an expired token, where the CI
half, a helper, refreshes. A laptop deploy that must outlast the token can skip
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
  `CLOUDSDK_AUTH_ACCESS_TOKEN_FILE`.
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
with `heph.gcp.token_env()`, where a fake gcloud honours
`CLOUDSDK_AUTH_ACCESS_TOKEN_FILE` as the real one's `auth/access_token_file`
does.

## Recipes

<!-- TODO(D2): GKE kubectl through `gcloud container clusters
get-credentials`; EKS kubectl through `aws eks update-kubeconfig`; an on-prem
or OIDC cluster through `heph.k8s.exec_credential`, its exec plugin calling
back into heph. Name the test beside each snippet. -->

## Troubleshooting

<!-- TODO(D2): `heph auth explain`, `heph tool plugins`, and the common
errors verbatim (missing plugin entry, a source that yields no token, an
expired snapshot on a long rollout). -->
