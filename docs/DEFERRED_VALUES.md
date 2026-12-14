# Deferred values

A driver option's value has to be a literal in the BUILD file. But the value's
owner is usually somewhere else — a role ARN in the Terraform that created the
role, a registry per environment in a platform team's repo, a version in a
release process. Copying it in makes a second source of truth that someone has to
keep agreeing with the first, purely to satisfy heph.

```python
# //infra/aws/BUILD — the value's owner
target(
    name   = "role-arn",
    driver = "bash",
    deps   = {"tf": ["//infra/aws:*.tf", "//infra/aws:terraform.tfstate"]},
    run    = "terraform -chdir=$(dirname $SRC_TF) output -raw deployer_role_arn > $OUT",
    out    = ["role_arn.txt"],
)

# //auth/BUILD — where the literal used to be
target(
    name    = "aws",
    driver  = "auth.credential",
    sources = [heph.auth.oidc("github_actions", audience = WIF,
                              present = heph.auth.aws_web_identity(
                                  role = "${read://infra/aws:role-arn}"))],
)
```

Read the two together and the property that matters is visible: the ARN appears
exactly once in the repository, in the Terraform that defines it. heph reads it;
it does not hold a copy.

## Why this is not what every other build system does

Gradle, Bazel, Buck2, Pants and Nix each shipped an answer. They differ in surface
and agree in structure, because they all made the same choice: **the value crosses
the boundary as a bare string, and the thing that produced it never becomes a node
in the graph.** Three consequences follow mechanically.

**Change can only be detected by re-running the producer, eagerly, every
invocation.** With no edge to invalidate, the only way to notice a new value is to
go and look — before the graph exists, on every build, including the ones that hit
every cache. Bazel's `--workspace_status_command` is "a binary that Bazel runs
before each build". Gradle's `ValueSource` documents that `obtain()` "will be
called during each build … only fast-running commands should be used". That
sentence is the tell: it is an apology for a design in which the producer can
never be cached.

**The cache key can only be all-or-nothing.** Hash the string into every
consumer's key and over-invalidate (`--define` discarding the whole analysis
cache), or declare it invisible and sanction staleness (*"Bazel pretends that the
volatile file never changes"*). None of them can express the key that is actually
correct: *this action depends on the Terraform state's serial, not on the ARN
string.*

**Provenance ends at the string.** "Why did this rebuild?" bottoms out at
`environment variable 'X' has changed`. Nothing can say *"because `role_arn` moved
when state went from serial 41 to 42"*, because the graph never knew there was a
Terraform.

Each ecosystem then converged on the same workaround — commit a snapshot of the
computed value, to escape the per-build tax — and every one of those snapshots is
a second source of truth that drifts, undetectably, for exactly the reason the
snapshot was needed.

Here the producer **is** a node. It declares its own inputs, so it re-runs when the
thing that defines the value changes and not otherwise; a consumer's key derives
from the Terraform state rather than from the ARN string; and `heph inspect deps`
can say which field wanted it.

## The mechanism

Two moments. At **parse** the reference becomes an edge; at **run** the bytes
arrive.

```
LOAD                      PARSE                        RUN
the author writes         an edge is synthesized       the bytes are substituted
role = "${read://…}"      Input{hashed:true,           role = "arn:aws:iam::…"
                                runtime:false}

WHAT EACH HASH SEES
                          def hash                     hashin
                          the reference, verbatim      the producer's hashout
                          never the resolved value     via the ordinary dep path
```

The def hash covers the **unresolved** reference, which is what keeps
`heph query` and `heph inspect def` from triggering a build. The producer's
content still reaches `hashin`, because `hashin` is the def hash plus the hashouts
of hashed inputs. **No new hashing rule is introduced at any point** — the correct
behaviour is a structural consequence of where the work happens rather than a rule
anyone follows.

Each piece already existed: a driver synthesizing an edge that is not in the BUILD
`deps` list is what `runner` does; a producer's content reaching a consumer's key
is what `inputs_result_meta` does for every hashed input.

## Three layers, and a driver touches only the third

An earlier shape left three obligations on the plugin author: type the field,
collect its edges at parse, substitute at run. Both "remembers" fail **silently** —
a missed edge means the producer never builds and the value never enters the key; a
missed substitution means `"${read://infra:role-arn}"` is used as the ARN. That is
the exact bug class this exists to remove, reintroduced one layer down.

| | |
|---|---|
| **host** | walks `TargetSpec.config` for references at any nesting depth, appends `Input`s to `def.inputs` after `parse`, reads the producers, fills `RunRequest.deferred`. Cannot be forgotten; the driver never participates. |
| **shared decoder** | `String::from_spec_value` rejects `${read:…}` — so a reference in `out`, `deps`, `name` or a glob is a parse error in **every driver at once**, with no driver code and no schema flag. |
| **driver** | one field type changes: `role: String` → `role: Deferred<String>`. Reading it requires a `&RunRequest`, so forgetting to resolve is a compile error. |

The walk is over the raw `Value` tree, which is what makes it work where a flat
per-field schema could not: a credential's `sources = [heph.auth.oidc(…)]` is a
list of maps of maps, and the reference sits three levels inside it.

**The entire diff to make a field deferrable:**

```diff
 #[derive(Spec)]
 struct MySpec {
-    role: String,
+    role: Deferred<String>,
 }
```

No parsing, no edge collection, no substitution call, no schema annotation. The
`accepts_deferred` flag on the driver's schema is derived from the field types, so
there is nothing to remember there either.

## Grammar

| Form | Resolves to | Edge | Transitives |
|---|---|---|---|
| `${read://pkg:name}` | contents of the producer's single output, surrounding whitespace trimmed | `(hashed, not staged)` | no |
| `${runtime_read://pkg:name}` | as `${read:}`, but kept out of the key — a label; see [Config, label or credential](#config-label-or-credential) | `(not hashed, not staged)` | no |
| `${src://pkg:name}` | the sandbox path of the producer's single file | `(hashed, staged)` | **no** |
| `${resource:<pool>}` — any configured pool; in any deferrable field | this run's allotment of the pool, rendered by its unit: `cpu` whole CPUs rounded up, `bytes` and `count` the integer | none | **no** |
| `${endpoint:<name>}` — a declared endpoint; only in an entrypoint's run fields (`run`, `env` of `exec`/`bash`) | `127.0.0.1:<port>`, from the run's endpoint binding: the port `--endpoint` gave, else the declared default | none | **no** |

**`${endpoint:…}` names no target either**, and is narrower than
`${resource:}`. heph claims it only for a well-formed endpoint name
(`[a-z][a-z0-9_]{0,31}`), and claims and **refuses** the spellings only a
mistyped name takes: `${endpoint:}`, a name over 32 characters, and a
name-shaped argument with a non-ASCII character (`${endpoint:dëbug}`). Every
other spelling (`${endpoint:-x}`, `${endpoint:0:3}`, `${endpoint:Debug}`) is
the shell's and is left as written. A claimed reference is refused when the
target is linked unless the target is an entrypoint (`entrypoint = True`)
that declares the name; a build target is never bound to a client. It is
refused outside the run fields — a dependency's transitive `env`, a
`template`'s `vars`, `out`, a param's default — and in a credential, whose
material is shared across invocations while a binding belongs to one. It
never reaches a hash: the def hash covers the reference text, the port is
the run's, and an entrypoint is never cached. See
[`ATTACH.md`](ATTACH.md#endpoints).

**`${resource:…}` names no target**, so it has no `//`, adds no edge and never
reaches `hashin`: the def hash covers the reference text, and an artifact built
under `-j 8` serves a run under `-j 1`. It is substituted at run by the host,
for a target's own config (in one pass with any `${read:}` or `${src:}` beside
it). Like the other kinds it may not ride `transitive`: a dependency's
transitive `env` takes no reference. It is the only way a target learns its allotment: heph exports
nothing of it to the environment. A target whose outputs then depend on the
number is not reproducible, and saying so with `cache = False` is the author's.

heph claims a `${resource:<arg>}` whose argument is pool-shaped
(`[a-z][a-z0-9_]{0,63}`), and refuses it when the target is linked unless it
names a configured pool the target reserves: `${resource:cpus}` (no such pool)
is an error with a did-you-mean and the `--resource cpus=<n>` route, and
`${resource:memory}` with no `memory` in its `resources` (or with
`memory: 0`) is an error naming the fix. Only an argument that
is not pool-shaped — `${resource:CPU}`, `${resource:-x}`, `${resource:2}` —
is left as written, like every construct heph does not own; so are
`${resources:cpu}` and a bare `${resource}`. Bash's `${resource:offset}` is
pool-shaped and so refused; write `${resource: offset}`. A run told no
allotment at all fails naming the target rather than substituting an empty
string. See `docs/RESOURCES.md`.

Either may name an output group — `${src://tools:cli\|bin}` — exactly as a dep
does, which is how you narrow a producer that emits more than one file.

`${src:}` is `$SRC_<GROUP>` finally available in an `exec` argv, and without a
`deps` entry to keep in sync. The difference from `$SRC_<GROUP>` is worth
knowing: that names a *group* and its value is the group's space-joined paths;
`${src://x:y}` declares the edge inline and is a single path.

**`${src:}` is a third cell, and that is deliberate.** `(hashed, staged)` is the
`deps` cell, and an edge there is also merged by `collect_transitive_deps` — the
producer's `transitive` tools, deps and env would follow into the consumer, and
`apply_transitive` folds those env *values* into the consumer's def hash by
reading `std::env::var`. So `${src://tools:go}` on a producer declaring
`transitive = {"env": {"GOFLAGS": pass}}` would move the consumer's cache key
with the host's `GOFLAGS` — for a target that only wanted a filename. Writing a
path expression asks for a path, so the edge carries an annotation that excludes
it from the merge. Take the artifact as an ordinary `deps` entry when you do want
the environment.


An **unknown kind is left untouched**, so `${FOO:-default}`, `${OUT}` and every
other shell construct survives being written in a deferrable field.

A template may mix literals and references, and may name more than one producer:
`"${read://infra:registry}/app:${read://infra:version}"`.

**A driver option has no escape, and needs none.** `$$` is a piece of the grammar
the shared tokenizer recognizes, but in a driver option it is *reproduced
verbatim* — `echo tmp.$$` is the shell's PID idiom and heph reproduces it byte for
byte, whether or not a `${read:…}` appears elsewhere in the same string. `$$`
unescapes to a literal `$` only in a **credential presentation**, which is a
document heph itself writes and therefore owns the escape for; see
[credentials](CREDENTIALS.md). One tokenizer, two consumers that disagree about
one piece, and both are right — a field whose meaning changed depending on whether
a reference happened to be elsewhere in it is the bug that split them.

**Reference-shaped fields refuse a `${…}` that is not theirs.** Every driver
checks a field's references with one predicate, `hcore::template::check_field_kinds`,
and a field gets one of two policies:
- **A value field** (`exec` `env`, `oci.image` `env`/`labels`/`cmd`, `build_args`,
  …) keeps a `${…}` that is not heph's as text. `${HOME}` in a command is the
  shell's.
- **A reference-shaped field** (a URL, an image ref or tag, a flake ref, an
  archive prefix) refuses one at parse, whether or not a reference is next to
  it. No URL, image reference or path the field names has a `${` in it, so one
  there is a typo (`${hashout}`, `${read:/x}`). A driver-local variable, such as
  `oci.push`'s `${image_hashout}`, is named in the policy.

In both, `$$` is text, and `${src:}`, `${resource:}` and `${endpoint:}` are
refused where a field has no use for them.

**A substituted value is not quoted, and in bash that is a code boundary.** In an
exec-mode `run` a reference fills one argv element, and argv needs no quoting. In
a bash `run` — and in `sh -c "…"` written from exec mode — the bytes are *spliced
into a shell program*, so a producer emitting `1.2.3; rm -rf /` runs it.

Two things make that worth stating rather than assuming. The bytes come from a
target in your own repository, which is the same trust boundary as any `run`
line — but a producer's output may have been **pulled from the shared remote
cache**, written by another machine, another user, another CI job. And splicing
is not passing: `["docker", "push", "${read://infra:registry}/app"]` in exec mode
passes one argument, while the same text in a bash `run` is shell source. heph
substitutes; it does not quote.

**A reference names an absolute address, and that is the whole discriminator.**
The kind name alone is not enough, because the shells and tools whose syntax
shares this shape are not going away — so `${read:X}` is heph's only when `X`
starts with `//`.

| written | what it is |
|---|---|
| `${read://infra:v}` | heph. In bash, a `src`-style expansion of an unset lowercase variable — an arithmetic error, or `""` |
| `${src::3}` | bash: the first three characters of `$src` |
| `${src:0:3}` | bash: the same, spelled with an explicit offset |
| `${FOO:-default}` | bash: `$FOO`, or `default` |
| `${FOO:-${BAR}}` | bash: `$FOO`, or else `$BAR` |

The `:name` and `./` relative forms an address elsewhere accepts are deliberately
**not** claimed here: `${src::3}` is the exact text of a real bash idiom, and no
diagnostic is worth taking it over. One predicate (`template::claims`) answers
"is this heph's?" for the spec decoder, the engine walk and the substitution
alike — two answers would be the silent misclassification this exists to prevent.

**Brace forms nest, and a `}` closes the `${` it matches by depth**, so
`${FOO:-${BAR}}` is one form, somebody else's, reproduced byte for byte. **A
reference heph resolves inside one is refused**: `${FOO:-${read://a:b}}` is
reproduced verbatim as `FOO`'s, so the inner reference would silently never
resolve. `${VAR:-default}` is the commonest bash brace form there is, so this
one is loud. A missing outer `}` (`${FOO:-${BAR}`) is unterminated, as it is to
bash.

## The refusal

> A deferred value changes what a target **does**. It never changes which targets
> **exist**.
>
> The reference is static and written in the BUILD file. Only the bytes arrive
> late.

A reference is rejected in `deps`, `tools`, `runner`, `scratch`, `out`, `name` and
`labels` — everything that decides graph shape or identity. That line buys three
things: cycle detection still works at parse, because every edge is known before
anything runs; `heph query` and `heph inspect def` never trigger a build; and
evaluation never blocks on one.

That last is the whole of Nix's import-from-derivation problem. IFD forces a build
inside single-threaded evaluation, so `nix eval` and `nix flake show` stop working
without a builder, network and credentials, and evaluations serialize. nixpkgs
forbids it outright. What is here is IFD with the recursion cut off at one level: a
leaf value, resolved after the graph is known, in a phase that was already going to
run the producer.

**Watch for selectors dressed as values.** Some fields look like values and are
really selectors — an address filter, a glob in `out`, a `runner`. None may be
deferrable, and the enforcement is simply that no driver types them as accepting
one. A **runner spec is never deferrable**, as a standing rule: a runner target's
fingerprint is what moves every consumer's cache key when the environment moves,
and deferring it would make the identity of every target in the workspace depend on
a build output.

## There is no `${env:NAME}`

An earlier draft had one: a host environment variable, snapshotted at parse and
hashed. It is not here, and the reason is worth writing down, because it will be
proposed again.

It fails on its own terms. `${env:NAME}` is *legal bash* — `${var:offset}`, where
a bare identifier is a valid arithmetic expression — so in a `run` it silently
means something else already. Getting the value into the def hash requires
substituting it into the spec **before** `parse`, which is also before the shared
decoder that refuses a reference in `out`, `deps`, `runner` and `name`; a value
from the ambient environment could then decide graph shape, and `inspect spec`
would no longer show what the author wrote. And it reaches a credential
declaration, where an `Input` is `hashed: false` by design, so nothing would fold
it into any key at all.

Every one of those disappears if the value enters through a node, which costs one
target and needs no new mechanism:

```python
target(
    name     = "role",
    driver   = "bash",
    pass_env = ["AWS_ROLE_ARN"],
    cache    = False,
    out      = "role.txt",
    run      = 'printf %s "$AWS_ROLE_ARN" > $OUT',
)

role = "${read://:role}"
```

That is strictly better than the reference would have been. `pass_env` hashes the
variable's **name** as well as its value, so "why did this rebuild" has an
answer; `cache = False` states the freshness choice out loud instead of implying
it; `heph inspect deps` shows `//:role` as an edge; and the refusals above apply
to it like any other producer.

## Config, label or credential

A `${read:}` producer is an ordinary target, so its output is written to the cache
— local and, if configured, remote and shared. That single fact decides the
boundary between this and [credentials](CREDENTIALS.md), and two questions place
a value in one of three boxes:

> **Would you commit it?**
>
> No → it is a **credential**, and it belongs to the other mechanism: never
> hashed, never cached, acquired at run.
>
> Yes → **would you accept a stale copy of it?**
>
> - No → it is **configuration**. `${read:}`: hashed, cached, an ordinary target.
>   The value changing rebuilds everything that reads it.
> - Yes → it is a **label**. `${runtime_read:}`: public, read at run, never
>   hashed.

An ARN, a project id, a registry host, a cluster endpoint: all public names, and
all configuration — a build pointed at the wrong one is a wrong build. A token, a
private key, a Rancher kubeconfig: credentials. A version string stamped into a
binary, a build number, a commit id in an `--version` banner: labels.

### `${runtime_read://pkg:name}`: a label

`${runtime_read://pkg:name}` (with `|group`, as for `${read:}`) is the contents of
the producer's single output, read and substituted exactly as `${read:}` is — same
trim, same 64 KiB cap, same single-line and single-file rules — with one
difference: **the value never reaches the consumer's key.** The edge is
`(not hashed, not staged)`: the def hash covers the reference text, and nothing of
the producer's content reaches `hashin`.

What you accept by writing one: **the artifact carries the value it was built
with.** A later build whose value differs, and whose hashed inputs do not, is a
cache hit — and gets the old value, from the local cache and from a shared remote
cache alike. One CI job's artifact can carry another commit's build number. That
is the point (a new version string does not relink every binary), and it is why
the question above is "would you accept a stale copy?", not "is it public?".

The producer is **built and read only on a miss.** A consumer hit, local or
remote, builds and reads nothing, so a `${runtime_read:}` producer that is slow or
flaky costs nothing on a warm build. Its target *definition* is still loaded while
the consumer's inputs are expanded, so a deleted or unparseable producer fails a
hit too; a producer that fails to build, or emits several files or more than
64 KiB, fails only a miss.

To refresh a stale label, make the consumer miss:

- change a hashed input of the consumer (any source, dep or config it hashes), or
- bypass the cache for that run: `heph run --force <consumer>` re-runs the
  matched targets and reads the producer's current value.

There is no third way, and no flag that rebuilds "only if the label moved":
knowing that would mean building the producer on every hit, which is what the
form exists to avoid.

**A label, never a selector.** The value may describe what was built; it may not
choose *what* is built, fetched or pushed — an unhashed selector would be the
silently-wrong-build direction `docs/EXEC_RUNNERS.md` warns about. Where it is
accepted:

- `exec`/`bash` `run`, and `env`/`runtime_env` values;
- the `go.link` driver's link flags (`-X main.version=${runtime_read://…}`);
- the `template` driver's `vars` and the `textfile` driver's `text`;
- `oci.image`'s `env` and `labels` values: data written into the image
  config, which choose nothing heph builds or fetches;
- `docker_build`'s `cache_from` and `cache_to`. These were already off the def
  hash, an existing exemption: what the builder's cache holds can change under
  a fixed key (`cache_to = ["type=inline"]` writes cache metadata into the
  image config). A `${runtime_read:}` adds no divergence that a literal ref did
  not already have. A `${read:}` there does add a hashed edge, so the producer
  moving costs a miss, never a wrong build.

**One accepted exception that selects content: the Go GOROOT.** The managed Go
drivers (`go.golist`, `go.compile`, `go.link`, `go.download`) read a launcher
toolchain's GOROOT from its probe target with `${runtime_read://…}`, and GOROOT
chooses the compiler and the standard library. It is sound because the probe's key
is a subset of the consumer's hashed inputs: the probe is a function of the
toolchain and the consumer's effective runner, and the consumer hashes both (the
probe's address names exactly those two, `@heph/go/probe:goroot@tool=…,runner=…`).
The runner's *address* reaches no def hash (the def hash takes the marker and the
toolchain address, not the reference text), so renaming a runner target re-keys
nothing. A test pins the subset. No other consumer may select content this way.
See [Your own toolchain target](GO_MODULES.md#your-own-toolchain-target).

Where it is refused at parse, with a message that names it:

- `http_fetch`'s `url`, `oci.push`'s `ref`, `oci.tag`/`oci.exists`'s `ref`
  and `tags`, `oci.pull`'s `ref`, `oci.load`'s `tag`, `docker_build`'s `stage`,
  `oci.image`'s `entrypoint`, `cmd`, `user`, `workdir` and `exposed_ports`,
  `archive.create`'s `prefix` and `nix`'s `nixpkgs` — each selects content or
  decides what the output does;
- `docker_build`'s `build_args` values. A build arg reads as a value where it
  is written, but the Dockerfile, a separate file, decides what it does, and
  can make it a selector (`ARG D` + `FROM alpine@sha256:${D}`, `COPY
  --from=${X}`, `BUILDKIT_SYNTAX`). An unhashed selector serves the old base on
  a hit. Stamp a version with `${read:}`, or with an `oci.image` label;
- a credential declaration or presentation — what an identity is cannot be a
  label;
- every field that takes no reference at all: `out`, `deps`, `runner`, names, and
  a dependency's `transitive`.

A target whose config carries a `${runtime_read:}` folds a constant marker,
`runtime_read/1`, into its def hash. A heph that predates the form passes the
reference through as literal text and — since the edge adds nothing to `hashin` —
would otherwise compute the same key, and could put an artifact stamped with the
literal text into a shared cache. Targets without the form keep their keys.

`${read:}` and `${runtime_read:}` of one producer on one target are two edges: the
hashed one keeps the producer's content in the key, whatever order they are
written in.

## Freshness, and the bootstrap cycle

A target running `terraform output` with no declared inputs never re-runs. Three
answers, best first:

| Approach | Re-runs when | Cost |
|---|---|---|
| declare the source as `deps` — `*.tf`, `terraform.tfstate` | the thing that defines the value changes | none on a warm cache |
| `cache = False` | every invocation | the command, every build — the Gradle tax, taken deliberately |
| a refresh target run by hand | when someone runs it | none, but drift is possible |

Lead with the first. It is available here and not in any of the prior art,
precisely because the producer is a node that can declare inputs.

**The cycle that will actually happen:** `//infra:role-arn` runs Terraform, which
needs AWS credentials to read remote state; the credential needs the ARN. That is a
real cycle and the first thing anyone will hit. It is caught at parse and named,
because every edge is known before anything runs. The answer is two credentials —
a bootstrap identity that reads state, and a derived identity that does the work —
which is the shape the credentials design already uses for delegation.

## Failures

| When | Behaviour |
|---|---|
| the producer exits non-zero | fail, naming the producer and showing its log — the same shape as any failing dependency, because that is what it is. The consuming *field* is not in this message: the producer is reached while computing the consumer's `hashin`, before anything substitutes. The synthesized edge records it in its origin id (`option\|run[1]`), internal correlation that no message, `--json` or inspect output says (except `heph inspect def`, which prints the hashed definition as it is); `heph inspect deps` lists the producer as an ordinary dependency |
| the output is zero bytes | fail. A silently-empty ARN is worse than a stopped build |
| the output has more than one line | fail; do not take the first line |
| the producer emits several files | fail, listing them, pointing at `\|<group>` |
| a `${src:}` producer emits several files | fail, listing them, pointing at `\|<group>` — checked against the staged file list, so the message is what is actually there |
| a `${src:}` producer emits nothing | fail; there is no path to substitute |
| a `${src:}` in a credential declaration | fail at parse: a credential has no sandbox |
| a `${runtime_read:}` producer fails, or its output breaks a rule above | fail **on a miss only**: on a hit the producer is not built. Its definition is still loaded, so a deleted or unparseable producer fails a hit too |
| a `${runtime_read:}` where it would select content (http `url`, oci `ref`/`tags`, a credential) | fail at parse, naming `${runtime_read://…}`: a label, never a selector |
| a reference in a field that does not accept one | fail at parse, in every driver at once |
| the driver's plugin predates this feature | fail at parse, naming the driver |

## What ships, and what does not

**Ships:** `${read://…}`, the host-side walk and edge append, resolution from the
store, `RunRequest.deferred`, `Deferred<String>`, the `//`-address claiming rule,
the whole-driver schema gate — and `${src://…}`, whose path is filled in by the
managed-driver layer, the only place that knows where an artifact landed (under
FUSE the sandbox root is redirected after the host has set it). Consumers: the
credential driver's presentation templates, the `exec` driver's `run`, `env`
and `runtime_env` values in **both exec and bash mode**, `oci.push`'s `ref`, and the `template` driver's
`vars` (`${read:}` only — it renders without a sandbox, so `${src:}` is refused at
parse; see [TEMPLATE.md](TEMPLATE.md)), the `textfile` driver's `text` (likewise
no sandbox and no `${src:}`: `text = "version=${read://:ver}"` needs no
template), and `http_fetch`'s `url`; in the OCI
family, `oci.image`'s `env` and `labels` values, `entrypoint`, `cmd`, `user`,
`workdir` and `exposed_ports`, `docker_build`'s `build_args` values, `stage`,
`cache_from` and `cache_to`, `oci.pull`'s `ref` and `oci.load`'s `tag`;
`archive.create`'s `prefix` (checked at run as a literal is at parse, see
[ARCHIVE.md](ARCHIVE.md)); and `nix`'s `nixpkgs`
(`github:NixOS/nixpkgs/${read://nix:rev}`).
`${runtime_read://…}` ships with the same resolution and a narrower set of
consumers: the label fields listed under
[Config, label or credential](#config-label-or-credential).

`http_fetch`'s `url` takes `${read:}` only: `${src:}` names no URL and
`${resource:}` would make what is fetched depend on the allotment, so both are
refused at parse, as is any other `${…}` (see "Reference-shaped fields" below).
It needs `out`, since there is no URL to name the
file after at parse; and the resolved value gets at run the checks a literal url
gets at parse (an absolute `http`/`https` URL, and with `credentials` the https
and no-userinfo rules). A url with no reference hashes exactly as before. `heph.gh.release_asset` uses it to fetch a private
release asset from the API URL a release lookup resolved
([GH_RELEASES.md](GH_RELEASES.md)).

`oci.push`'s `ref` also takes `${image_hashout}`. That one is **not** a deferred
value: the host does not resolve it, and it adds no edge. It is a driver-local
variable, and the driver replaces it with the hashout of the image it pushes:

```python
target(name = "push", driver = "oci.push", image = ":img", ref = "${read://infra:registry}/app:${image_hashout}")
```

It needs no edge of its own: `image` is already a hashed input, so the value
cannot change without the push's key changing too. Any other `${…}` in `ref` is
refused at parse, so a typo such as `${hashout}` does not reach the registry as
part of a tag.

Kind-less `${name}` forms belong to the driver that reads the field; the host
never claims one. A host-level variable would need a kind.

The hashout is heph's content hash of the image archive, **not** the registry
digest: it is not what `docker images` or the registry reports, and it moves if
heph's packing or hash scheme does. An `oci.push` target's output is the
reference it pushed, resolved and in full (`registry/repository:tag`, `latest`
when `ref` named no tag), in `<name>.ref`: `heph r //app:push` prints its path,
and `${read://app:push}` hands it to the next target.

`${src:}` is refused in a credential declaration: a credential is a document the
host reads, not a target that runs, so there is no sandbox for a path to point
into.

An earlier draft of this design excluded bash, on the grounds that `${src:0:3}`
is valid bash and accepting references there would create a collision an escape
rule could only document. The claiming rule removes the collision instead: heph
takes a `${…}` only when its argument is an absolute address, and `${src:0:3}`,
`${src::3}` and `${FOO:-d}` are not. `${read://a:b}` is meanwhile an arithmetic
error for a set `read` and `""` for an unset one, so claiming it takes nothing
from anybody. `$$` is untouched, because it is not `${` — `echo tmp.$$` still
prints a PID.

`$SRC_<GROUP>` is still there and is still the right tool for a *declared dep
group*: it names a group, and its value is the space-joined list of that group's
paths. `${read://x:y}` declares the edge inline and is a single value. They are
different things that happen to overlap.

In `env` and `runtime_env` only a **value** may hold a reference; a variable's
name may not, because the walk does not substitute map keys. `runtime_env`'s text
stays out of the def hash as before, but its reference is the same hashed edge as
anywhere else, so a runtime-only variable fed by `${read:}` still moves the key
when the producer's content does — "runtime only" describes the literal, not a
computed value. An `env` handed down through a dep's `transitive` is never
resolved (the walk covers the target's own config), so a reference of any kind
there — `${read:}`, `${src:}` or `${resource:}` — is refused at
`apply_transitive`, naming ``transitive `env.<name>` ``.

**Does not ship yet:** `heph.core.read()` as a Starlark function, which is
discoverability rather than capability; `inspect deps` "via" lines and
`inspect def --resolved`; and `${hashout://pkg:name}`, a producer's content hash
without its bytes (what `oci.push`'s `${image_hashout}` is, for any field).

**Refused on purpose.** A field that takes no reference is not an oversight; the
ones a reader is most likely to ask about:

| Field | Why not |
|---|---|
| `http_fetch` `headers` | where API tokens travel; a `${read:}` producer's output is cached, locally and remotely. Use `credentials` |
| `http_fetch` `sha256` | a pin is a reviewed literal, and parse reads it for the unpinned and credentialed checks |
| `gh.asset_url` `api` | the allowlist the credentials are sent under; it must be static and reviewable |
| `heph.gh.release_asset(...)` args | used at load: percent-encoded into URLs and turned into names and `out` |
| `oci.layer` `prefix`, `mode` | normalized or parsed at parse and hashed in that form |
| `oci.image`/`docker_build`/`oci.pull` `platforms`, `oci.load` `platform`, `docker_build` `builder` | shape the deps, the probe and the per-platform contexts at parse |
| `docker_build` `secrets`, `ssh` | their hermeticity check runs at parse |
| `go.compile` `gcflags`, `build_tags`, `goexperiment` | must agree across a link's archives, or decide which files are inputs; stamping belongs on `go.link` `flags` |
| `go.download` `module`/`version`, `go.toolchain` `version`/`sha256` | choose what is fetched and name the target, or make what is verified a build output |
| `nix` `packages`, `programs`, `system` | `programs` become the output groups at parse, and `packages` must agree with them |
| every runner spec (`devenv`, `oci` runner) | a runner's fingerprint keys every consumer |
| booleans, integers, enums | by type: only strings take a reference |

## ABI

`ABI_SEMVER` 0.9.0 → 0.10.0. `RunRequest`/`ManagedRunRequest` gained
`map<string, string> deferred`; `Schema` gained `bool accepts_deferred`. Both
additive and cold-path.

The bump exists for the schema field. An old plugin's `String` decoder rejects
nothing, so it would read `"${read://infra:role-arn}"` as a literal and run the
target with the reference text as the value. `accepts_deferred` decodes as `false`
for anything that has not said otherwise, so the host refuses the reference at
parse instead — loudly, naming the driver.

The reservation also closes the reverse direction: if a driver ever changes a field
back from `Deferred<String>` to `String`, a BUILD file containing a reference fails
loudly rather than silently using the literal. And `Deferred<T>`'s `Hash` delegates
to the raw text, so retyping an existing field leaves its def hash byte-identical —
without that, every target of that driver invalidates on upgrade and a mixed fleet
double-populates the shared remote.

`example/deferred/` is a worked package: two producers, one `exec` consumer, and
the two `heph inspect hashin` runs that show the key deriving from what the value
was derived from rather than from the string.
