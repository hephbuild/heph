# Deferred values

A deferred value lets a driver option take its value from the output of another
target. `${read://pkg:name}` in the option is a reference to that target, and
heph replaces it with the target's output when it runs the consumer.

Without it, the value has to be a literal in the BUILD file. But the owner of the
value is usually somewhere else:

- a role ARN is in the Terraform that created the role;
- a registry per environment is in the repository of a platform team;
- a version is in a release process.

A copy in the BUILD file is a second source for the value. Someone has to keep
the two equal, only for heph.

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
    sources = [heph.gh.actions_id_token(audience = WIF,
                                        present = heph.aws.web_identity(
                                            role = "${read://infra/aws:role-arn}"))],
)
```

The ARN appears exactly once in the repository, in the Terraform that defines it.
heph reads it and does not hold a copy.

On this page, the **producer** is the target that a reference names, and the
**consumer** is the target whose option holds the reference.

## Why this is not what every other build system does

Gradle, Bazel, Buck2, Pants and Nix each have an answer. The answers look
different, but all have the same structure. **The value arrives as a bare string,
and the thing that produced it never becomes a node in the graph.** This has three
results.

**The build system must run the producer again on every build to see a change.**
There is no edge to invalidate. So it has to look for a new value before the graph
exists, on every build, also on one that hits every cache. Bazel's
`--workspace_status_command` is "a binary that Bazel runs before each build".
Gradle's `ValueSource` documents that `obtain()` "will be called during each build
… only fast-running commands should be used". In such a design, the producer can
never be cached.

**The cache key can only hold all of the value or nothing.** One choice is to hash
the string into every consumer's key, which invalidates too much: `--define`
discards the whole analysis cache. The other choice is to leave it out of the key
and accept old values (*"Bazel pretends that the volatile file never changes"*).
None of them can express the correct key: *this action depends on the Terraform
state's serial, not on the ARN string.*

**Nothing knows where the string came from.** The answer to "Why did this
rebuild?" ends at `environment variable 'X' has changed`. Nothing can say
*"because `role_arn` moved when state went from serial 41 to 42"*, because the
graph has no node for the Terraform.

The users of each of these tools then found the same workaround: they commit a
snapshot of the computed value, to avoid the cost on every build. Every such
snapshot is a second source for the value. It goes out of date, and nothing
detects that.

In heph the producer **is** a node:

- It declares its own inputs, so it re-runs only when the thing that defines the
  value changes.
- A consumer's key derives from the Terraform state, not from the ARN string.
- `heph inspect deps --json` says that the consumer wants it for a `${read://…}`
  (`"origin": "read"`).

## The mechanism

At **parse** the reference becomes an edge. At **run** the bytes arrive.

```
LOAD                      PARSE                        RUN
the author writes         an edge is synthesized       the bytes are substituted
role = "${read://…}"      Input{hashed:true,           role = "arn:aws:iam::…"
                                runtime:false}

WHAT EACH HASH SEES
                          def hash                     hashin
                          that a `read` stands there   the producer's hashout
                          never the resolved value     via the ordinary dep path
```

The def hash covers the **unresolved** reference, so `heph query` and
`heph inspect def` never cause a build. Of a `read` or a `src`, the def hash holds
the kind alone, not the address. So a producer that is renamed and writes the same
bytes moves no key. Of a `runtime_read`, the def hash holds the address too,
because what it reads is in no key ([`CACHE_KEYS.md`](CACHE_KEYS.md)).

The content of the producer of a `read` or a `src` still reaches `hashin`, because
`hashin` is made from the def hash and the hashouts of hashed inputs. **Deferred
values need no hashing rule of their own.** The behaviour is correct because of
where heph does the work.

Both parts of the mechanism exist for other inputs too. A `runner` is also an edge
that is not in the `deps` list of the BUILD file. `inputs_result_meta` brings the
content of every hashed input into the consumer's key.

## Three layers, and a driver touches only the third

A plugin author only gives the field its type. heph collects the edges at parse
and substitutes the values at run. If the author had to do these two, a mistake
would fail **silently**. With a missed edge, the producer never builds and the
value never enters the key. With a missed substitution, the target uses
`"${read://infra:role-arn}"` as the ARN.

| | |
|---|---|
| **host** | Walks `TargetSpec.config` for references at any nesting depth, appends `Input`s to `def.inputs` after `parse`, reads the producers, fills `RunRequest.deferred`. The driver has no part in this, so its author cannot forget it. |
| **shared decoder** | `String::from_spec_value` rejects `${read:…}`. So a reference in `out`, `deps`, `name` or a glob is a parse error in **every driver**, with no driver code and no schema flag. |
| **driver** | One field type changes: `role: String` → `role: Deferred<String>`. Reading it requires a `&RunRequest`, so code that does not resolve it does not compile. |

The host walks the raw `Value` tree. A flat schema per field could not find every
reference. A credential's `sources = [heph.gh.actions_id_token(…)]` is a list of
maps of maps, and the reference is three levels inside it.

**The entire diff to make a field deferrable:**

```diff
 #[derive(Spec)]
 struct MySpec {
-    role: String,
+    role: Deferred<String>,
 }
```

The driver needs no parsing, no edge collection, no substitution call and no
schema annotation. heph derives the `accepts_deferred` flag on the driver's schema
from the field types.

## Grammar

| Form | Resolves to | Edge | Transitives |
|---|---|---|---|
| `${read://pkg:name}` | contents of the producer's single output, surrounding whitespace trimmed | `(hashed, not staged)` | no |
| `${runtime_read://pkg:name}` | as `${read:}`, but kept out of the key: a label. See [Config, label or credential](#config-label-or-credential) | `(not hashed, not staged)` | no |
| `${src://pkg:name}` | the sandbox path of the producer's single file | `(hashed, staged)` | **no** |
| `${resource:<pool>}`: any configured pool, in any deferrable field | this run's allotment of the pool, rendered by its unit: `cpu` whole CPUs rounded up, `bytes` and `count` the integer | none | **no** |
| `${endpoint:<name>}`: a declared endpoint, only in an entrypoint's run fields (`run`, `env` of `exec`/`bash`) | `127.0.0.1:<port>`, from the run's endpoint binding: the port `--endpoint` gave, else the declared default | none | **no** |

heph **claims** a `${…}` when it takes it as a reference of its own. It then
resolves or refuses it. heph leaves every other `${…}` as written.

**`${endpoint:…}` names no target.** heph treats its spellings in three ways:

- It claims a well-formed endpoint name (`[a-z][a-z0-9_]{0,31}`).
- It claims and **refuses** the spellings that only a mistyped name has:
  `${endpoint:}`, a name over 32 characters, and a name-shaped argument with a
  non-ASCII character (`${endpoint:dëbug}`).
- Every other spelling (`${endpoint:-x}`, `${endpoint:0:3}`, `${endpoint:Debug}`)
  belongs to the shell, and heph leaves it as written.

When heph links the target, it refuses a claimed reference unless the target is
an entrypoint (`entrypoint = True`) that declares the name. A build target is never
bound to a client. heph also refuses the reference:

- outside the run fields: in a dependency's transitive `env`, a `template`'s
  `vars`, `out`, or a param's default;
- in a credential. Its material is shared across invocations, while a binding
  belongs to one.

The port never reaches a hash. The def hash covers the reference text, the port
belongs to the run, and an entrypoint is never cached. See
[`ATTACH.md`](ATTACH.md#endpoints).

**`${resource:…}` names no target**, so it has no `//` and adds no edge. The
allotment never reaches `hashin`: the def hash covers the reference text, and an
artifact built under `-j 8` serves a run under `-j 1`. The host substitutes the
reference at run, for a target's own config, in one pass with any `${read:}` or
`${src:}` beside it. Like the other kinds, it may not be in `transitive`: a
dependency's transitive `env` takes no reference.

It is the only way a target learns its allotment: heph exports nothing of it to
the environment. A target whose outputs then depend on the number is not
reproducible. Its author must say so with `cache = False`.

heph claims a `${resource:<arg>}` whose argument has the form of a pool name
(`[a-z][a-z0-9_]{0,63}`). When heph links the target, it refuses the reference
unless it names a configured pool that the target reserves:

- `${resource:cpus}` (no such pool) is an error. It suggests a close name and
  `--resource cpus=<n>`.
- `${resource:memory}` with no `memory` in the target's `resources`, or with
  `memory: 0`, is an error that names the fix.
- Bash's `${resource:offset}` has the form of a pool name, so heph refuses it.
  Write `${resource: offset}`.

heph leaves an argument of any other form as written (`${resource:CPU}`,
`${resource:-x}`, `${resource:2}`). It also leaves `${resources:cpu}` and a bare
`${resource}`. A run that gets no allotment at all fails and names the target.
heph does not substitute an empty string. See `docs/RESOURCES.md`.

A reference that names a target may name an output group, exactly as a dep does:
`${src://tools:cli\|bin}`. Use this for a producer that emits more than one file.

`${src:}` puts a path in an `exec` argv, where `$SRC_<GROUP>` does not work, and
it needs no `deps` entry. `$SRC_<GROUP>` names a *group*, and its value is the
paths of the group, joined with spaces. `${src://x:y}` declares the edge inline and
is a single path.

**The edge of a `${src:}` brings no `transitive` of the producer.** An entry in
`deps` is `(hashed, staged)` too, but `collect_transitive_deps` also merges it: the
producer's `transitive` tools, deps and env reach the consumer. `apply_transitive`
then reads `std::env::var` and puts those env *values* in the consumer's def hash.
Take a producer that declares `transitive = {"env": {"GOFLAGS": pass}}`. If
`${src://tools:go}` were merged, the host's `GOFLAGS` would move the key of a
consumer that only wants a file name. So the edge has an annotation that excludes
it from the merge. When you do want the environment, use an ordinary `deps` entry.

**heph leaves a form that is not its own untouched.** So you can write
`${FOO:-default}`, `${OUT}` and every other shell construct in a deferrable field.

**heph also leaves a `${word://…}` whose word it does not know, unless the target's
driver says otherwise.** heph cannot tell a misspelled reference from text that a
program means. So a typo such as `${raed://a:b}`, or a kind only a newer heph has,
reaches the command as it is. A driver for which such text can only be a mistake
sets `strict_references` for the target. heph then refuses the target once it is
parsed, before anything runs: in a run, in `heph validate`, and in a query that
needs its def.

- **`bash` always sets it.** To bash, `${raed://a:b}` is the substring of `raed`
  at the offset `//a:b`. That is an arithmetic error whenever `raed` is set, so no
  script needs this text. Every other builtin driver, `exec` included, leaves the
  text alone.
- **The rule** is a word of letters, digits and `_`, and `://` directly after it.
  It holds in any value or key of the target's options, inside another `${…}` too.
  `resource` and `endpoint` count as unknown there: they have no form with `://`.
  A shell's own forms have something else in that place, and heph never refuses
  them: `${v}`, `${v:-a}`, `${v/a/b}`, `${v//a/b}`, `${v:1:2}`, `${#v}`,
  `${v:-http://x}`, `${v:-${w}}`.
- **heph does not interpret quotes.** So it refuses the text in single quotes, in a
  comment, in a quoted heredoc and after a backslash as well. To write it in a
  script, keep the `$` and the `{` apart: `'$''{raed://a:b}'` prints
  `${raed://a:b}`. This is not possible in an option that is not a script, such as
  an `env` value. Set the variable in the script instead.
- `strict_references` is in no hash, because it only refuses.
  `heph inspect def --json` shows it.

An escape is an odd number of `$` before the `${`. A driver keeps the escape as
written, with both `$`.

A template may mix literals and references, and may name more than one producer:
`"${read://infra:registry}/app:${read://infra:version}"`.

**A driver option has no escape, and needs none.** The shared tokenizer knows `$$`,
but in a driver option heph *reproduces it verbatim*. `echo tmp.$$` prints the PID
of the shell, so heph keeps it byte for byte, whether or not a `${read:…}` is
elsewhere in the same string. Otherwise a reference elsewhere in a field would
change what the rest of the field means.

`$$` becomes a literal `$` only in a **credential presentation**. That is a document
heph itself writes, so heph defines its escape. See [credentials](CREDENTIALS.md).

**heph does not quote a substituted value, and in bash the value becomes code.** In
an exec-mode `run` a reference fills one argv element, and argv needs no quoting. In
a bash `run`, and in `sh -c "…"` written from exec mode, the bytes become *part of a
shell program*. So if a producer emits `1.2.3; rm -rf /`, the shell runs it.

Two facts matter here:

- **Where the bytes come from.** The producer is a target in your own repository,
  which you trust as much as any `run` line. But its output may come **from the
  shared remote cache**, where another machine, user or CI job wrote it.
- **Where the bytes go.** In exec mode,
  `["docker", "push", "${read://infra:registry}/app"]` passes one argument. The same
  text in a bash `run` is shell source.

**heph claims a reference to a target only when it names an absolute address.**
`${read:X}` is heph's only when `X` starts with `//`. The name of the kind alone is
not enough, because shells and other tools have syntax of the same form.

| written | what it is |
|---|---|
| `${read://infra:v}` | heph. To bash it would be a substring of the variable `read`: an arithmetic error when it is set, `""` when it is not |
| `${src::3}` | bash: the first three characters of `$src` |
| `${src:0:3}` | bash: the same, spelled with an explicit offset |
| `${FOO:-default}` | bash: `$FOO`, or `default` |
| `${FOO:-${BAR}}` | bash: `$FOO`, or else `$BAR` |

Elsewhere, an address may have the relative forms `:name` and `./`. heph does
**not** claim them here, because `${src::3}` is valid and common bash. One
predicate (`template::claims`) answers "is this heph's?" for the spec decoder, the
engine walk and the substitution. If two of them gave different answers, a
reference could silently stay unresolved.

**Brace forms nest, and a `}` closes the `${` it matches by depth.** So
`${FOO:-${BAR}}` is one form that is not heph's, and heph reproduces it byte for
byte. **heph refuses a reference of its own inside such a form.** It would reproduce
`${FOO:-${read://a:b}}` verbatim, and the inner reference would silently never
resolve. `${VAR:-default}` is a very common bash form, so heph reports this as an
error. A missing outer `}` (`${FOO:-${BAR}`) is unterminated, as it is to bash.

## What heph refuses, and where

heph reads the references of a target itself, in one walk over its options
before the driver parses them. It gives the driver the strings already split
(`hcore::references`, `engine/deferred.rs`). heph checks `transitive` when it
takes the spec, for every provider and driver (`engine/references.rs`).

| Where | A reference there |
|---|---|
| A value of the target's options, at any depth | resolved, if the driver's field takes one; refused by the field otherwise |
| A map's key, or an option's own name | refused: ``//a:b: `env` has a reference in a key, `${read://a:c}`; heph resolves references in values only.`` |
| Anywhere in `transitive`: an `env` name or value, an address's argument, a filter | refused: ``//a:b: `transitive` has a reference in `env.VER`, `${read://ver:v}`; a consumer has no edge to its target. Put the value in the consumer's own options.`` |
| `${param:<name>}` in `transitive` of a target with params | refused: heph fills params into the target's own options only |
| Any of these, not closed or inside another `${…}` | refused: ``//a:b: `env.X` has `${read://` where heph cannot read it: the reference is not closed, or is inside another `${…}`. Give it a value of its own.`` |

heph refuses only a reference of a kind it resolves. A word heph does not know is
text in all of these places, inside another `${…}` too. There are two exceptions:

- the options of a target whose driver sets `strict_references`, as `bash` does;
- a credential's `present`, which is a document heph writes, not a shell's text.

heph refuses a word it does not know in both.

A `${` may never close and have no reference that begins in it
(`sed 's/${/X/'`). heph refuses it in a value. In a key and in `transitive` it is
plain text.

## The refusal

> A deferred value changes what a target **does**. It never changes which targets
> **exist**.
>
> The reference is static and written in the BUILD file. Only the bytes arrive
> late.

heph rejects a reference in `deps`, `tools`, `runner`, `scratch`, `out`, `name` and
`labels`, which decide the shape of the graph or the identity of a target. This
has three results:

- heph still detects cycles at parse, because it knows every edge before anything
  runs.
- `heph query` and `heph inspect def` never cause a build.
- Evaluation never waits for a build.

Nix's import-from-derivation (IFD) has the opposite of the last one. IFD forces a
build inside single-threaded evaluation. So `nix eval` and `nix flake show` do not
work without a builder, network and credentials, and evaluations run one after
another. nixpkgs forbids it. A deferred value is only a leaf value. heph resolves
it after the graph is known, in a phase that runs the producer anyway.

**Some fields look like values and are selectors**: an address filter, a glob in
`out`, a `runner`. None may be deferrable. What enforces this is that no driver
gives them a type that accepts a reference.

A **runner spec is never deferrable**. The fingerprint of a runner target moves
every consumer's cache key when the environment changes. With a deferred runner
spec, the identity of every target in the workspace would depend on a build output.

## There is no `${env:NAME}`

heph has no reference to a host environment variable, for these reasons:

- `${env:NAME}` is *legal bash*: it is `${var:offset}`, where a bare identifier is
  a valid arithmetic expression. So in a `run` it already means something else, and
  the difference would be silent.
- To get the value into the def hash, heph would have to substitute it into the spec
  **before** `parse`. That is also before the shared decoder that refuses a
  reference in `out`, `deps`, `runner` and `name`. A value from the host environment
  could then decide the shape of the graph. `inspect spec` would also not show what
  the author wrote.
- It could be in a credential declaration, where an `Input` is `hashed: false` by
  design. So the value would be in no key at all.

None of these problems exists when the value comes from a target. That costs one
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

This target is better than a reference to the variable:

- `pass_env` hashes the variable's **name** as well as its value, so "why did this
  rebuild" has an answer.
- `cache = False` says explicitly how fresh the value is.
- `heph inspect deps` shows `//:role` as an edge.
- The refusals above apply to it as to any other producer.

## Config, label or credential

A `${read:}` producer is an ordinary target, so heph writes its output to the
local cache and, if configured, to the shared remote cache. So a secret must not be
a deferred value: it is a [credential](CREDENTIALS.md). Two questions say which of
three kinds a value is:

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

Examples:

- **Configuration**: an ARN, a project id, a registry host, a cluster endpoint. All
  are public names, and a build that uses the wrong one is a wrong build.
- **Credentials**: a token, a private key, a Rancher kubeconfig.
- **Labels**: a version string stamped into a binary, a build number, a commit id in
  an `--version` banner.

### `${runtime_read://pkg:name}`: a label

`${runtime_read://pkg:name}` (with `|group`, as for `${read:}`) is the contents of
the producer's single output. heph reads and substitutes it exactly as `${read:}`,
with the same trim, the same 64 KiB cap, and the same single-line and single-file
rules. There is one difference: **the value never reaches the consumer's key.** The
edge is `(not hashed, not staged)`: the def hash covers the reference text, and
nothing of the producer's content reaches `hashin`.

By writing one, you accept that **the artifact holds the value it was built with.**
A later build can have another value and the same hashed inputs. It is a cache hit
and gets the old value, from the local cache or from a shared remote cache. The
artifact of one CI job can hold the build number of another commit. The advantage is
that a new version string does not relink every binary. So the question above is
"would you accept a stale copy?", not "is it public?".

heph builds and reads the producer **only on a miss.** When the consumer is a hit,
local or remote, heph builds and reads nothing. So a slow or unreliable
`${runtime_read:}` producer costs nothing on a warm build. heph still loads the
target *definition* of the producer when it expands the consumer's inputs. So:

- a producer that is deleted, or that heph cannot parse, fails a hit too;
- a producer that fails to build, or emits several files or more than 64 KiB, fails
  only a miss.

To refresh a stale label, make the consumer miss in one of two ways:

- change a hashed input of the consumer (any source, dep or config it hashes);
- bypass the cache for that run: `heph run --force <consumer>` re-runs the
  matched targets and reads the producer's current value.

There is no third way, and no flag that rebuilds "only if the label moved". To know
that, heph would have to build the producer on every hit, and `${runtime_read:}`
exists to avoid that.

**A label, never a selector.** The value may describe what was built. It may not
choose *what* is built, fetched or pushed. An unhashed selector would give a wrong
build with no error (see `docs/EXEC_RUNNERS.md`). Where it is accepted:

- `exec`/`bash` `run`, and `env`/`runtime_env` values;
- the `go.link` driver's link flags (`-X main.version=${runtime_read://…}`);
- the `template` driver's `vars`.

**There is one exception that selects content: the Go GOROOT.** Some Go drivers
(`go.golist`, `go.compile`, `go.link`, `go.download`, `go.lint`,
`go.lint_std_facts`) read the GOROOT of a launcher toolchain from its probe target,
with `${runtime_read://…}`. GOROOT chooses the compiler and the standard library.

This is correct because the probe's key is a subset of the consumer's hashed inputs.
The probe is a function of the toolchain and the consumer's effective runner, and
the consumer hashes both. The probe's address names exactly those two,
`@heph/go/probe:goroot@tool=…,runner=…`. Neither *address* reaches a def hash. The
def hash takes the marker and the pinned version or the kind of toolchain, not the
reference text. So renaming a runner or a toolchain target moves no key. A test pins
the subset. No other consumer may select content this way. See
[Your own toolchain target](GO_MODULES.md#your-own-toolchain-target).

Where it is refused at parse, with a message that names it:

- `http_fetch`'s `url`, the `ref` of `oci.push`, `oci.tag` and `oci.exists`, and
  `oci.tag`'s `tags`: each selects content;
- a credential declaration or presentation: an identity cannot be a label;
- every field that takes no reference at all: `out`, `deps`, `runner`, names, and
  a dependency's `transitive`.

A target's key says which kinds of reference its options hold
([CACHE_KEYS.md](CACHE_KEYS.md#the-bytes)). A heph that does not know a kind
passes the reference through as literal text. If the key did not hold the kinds,
that heph could compute the same key. It could then put an artifact stamped with the
literal text into a shared cache.

Every reference that names a target is an input of its own, one for each place it
is written in, also when two name the same producer. So `${read:}` and
`${runtime_read:}` of one producer are two inputs, and the hashed one keeps the
producer's content in the key. heph builds and reads the producer once.

## Freshness, and the bootstrap cycle

A target that runs `terraform output` with no declared inputs never re-runs. There
are three solutions, best first:

| Approach | Re-runs when | Cost |
|---|---|---|
| declare the source as `deps`: `*.tf`, `terraform.tfstate` | the thing that defines the value changes | none on a warm cache |
| `cache = False` | every invocation | the command, on every build |
| a refresh target run by hand | when someone runs it | none, but the value can be out of date |

Use the first one when you can. It is possible because the producer is a node that
can declare inputs.

**A cycle is likely with credentials.** `//infra:role-arn` runs Terraform, which
needs AWS credentials to read remote state, and the credential needs the ARN. heph
detects this cycle at parse and names it, because it knows every edge before
anything runs. The solution is two credentials: a bootstrap identity that reads the
state, and a derived identity that does the work. Delegation between
[credentials](CREDENTIALS.md) has the same form.

## Failures

| When | Behaviour |
|---|---|
| the producer exits non-zero | Fail, naming the producer and showing its log, as for any failing dependency. The consuming *field* is not in this message: heph reaches the producer while it computes the consumer's `hashin`, before it substitutes anything. The edge holds the field in its origin id (`option\|read\|run[1]\|0`). This id is internal, and no error message says it. `heph inspect def` and `heph inspect hashin --inputs` show it. `heph inspect deps` lists the producer as a dependency |
| the output is empty, or only whitespace | Fail. A silently empty ARN is worse than a stopped build |
| the output has more than one line | Fail. heph does not take the first line |
| the producer emits several files | Fail, listing them. Split the producer, narrow its `out`, or select a group with `\|<group>` |
| a `${src:}` producer emits several files | Fail, listing them, pointing at `\|<group>`. heph checks the staged file list, so the message shows the files that are there |
| a `${src:}` producer emits nothing | Fail: there is no path to substitute |
| a `${src:}` in a credential declaration | Fail at parse: a credential has no sandbox |
| a `${runtime_read:}` producer fails, or its output breaks a rule above | Fail **on a miss only**: on a hit heph does not build the producer. heph still loads its definition, so a producer that is deleted, or that heph cannot parse, fails a hit too |
| a `${runtime_read:}` where it would select content (http `url`, oci `ref`/`tags`, a credential) | Fail at parse, naming `${runtime_read://…}`: a label, never a selector |
| a reference in a field that does not accept one | Fail at parse, in every driver |
| no option of the driver takes a reference | Fail at parse, naming the driver |

## What ships, and what does not

**Ships:** `${read://…}`, the host-side walk and edge append, resolution from the
store, `RunRequest.deferred`, `Deferred<String>`, the rule that heph claims only a
`//` address, the refusal for a driver with no deferrable option, and `${src://…}`.

The managed-driver layer fills in the path of a `${src://…}`. Only this layer knows
where an artifact is: under FUSE the sandbox root is redirected after the host has
set it.

These options take a `${read://…}`:

- the credential driver's presentation templates;
- the `run`, `env` and `runtime_env` values of the `exec` driver, in **both exec and
  bash mode**;
- the `ref` of `oci.push`, `oci.tag` and `oci.exists`, and `oci.tag`'s `tags`;
- the `go.link` driver's link flags;
- the `template` driver's `vars`. It renders without a sandbox, so it refuses
  `${src:}` at parse. See [TEMPLATE.md](TEMPLATE.md);
- `http_fetch`'s `url`.

`${runtime_read://…}` has the same resolution, and fewer options take it: the label
fields listed under [Config, label or credential](#config-label-or-credential).

`http_fetch`'s `url` takes `${read:}` only:

- At parse, it refuses `${src:}`, which names no URL, and `${resource:}`, which
  would make what is fetched depend on the allotment.
- It refuses any other `${…}` beside the reference at parse. Text around it, braces
  included, is text.
- The target needs `out`, because at parse there is no URL to name the file after.
- At run, the resolved value gets the checks that a literal url gets at parse: an
  absolute `http`/`https` URL and, with `credentials`, the https and no-userinfo
  rules.

`heph.gh.release_asset` uses it to fetch a private release asset from the API URL
that a release lookup resolved ([GH_RELEASES.md](GH_RELEASES.md)).

`oci.push`'s `ref` also takes `${image_hashout}`. That one is **not** a deferred
value: the host does not resolve it, and it adds no edge. It is a variable of the
driver, which replaces it with the hashout of the image it pushes:

```python
target(name = "push", driver = "oci.push", image = ":img", ref = "${read://infra:registry}/app:${image_hashout}")
```

It needs no edge of its own: `image` is already a hashed input, so the value
cannot change without a change to the push's key. heph refuses any other `${…}` in
`ref` at parse, so a typo such as `${hashout}` does not reach the registry as
part of a tag.

A form without a kind, `${name}`, belongs to the driver that reads the field. The
host never claims one. A variable of the host would need a kind.

The hashout is heph's content hash of the image archive, **not** the registry
digest. It is not what `docker images` or the registry reports, and it changes if
heph's packing or hash scheme changes. The output of an `oci.push` target is the
reference it pushed, resolved and in full (`registry/repository:tag`, `latest`
when `ref` named no tag), in `<name>.ref`. `heph r //app:push` prints its path,
and `${read://app:push}` gives it to the next target.

heph refuses `${src:}` in a credential declaration. A credential is a document the
host reads, not a target that runs, so there is no sandbox that holds the path.

References also work in bash, and take no valid form from it. heph claims a
reference to a target only when its argument is an absolute address, and those of
`${src:0:3}`, `${src::3}` and `${FOO:-d}` are not. To bash, `${read://a:b}` is an
arithmetic error when `read` is set, and `""` when it is not, so no script needs it.
heph does not change `$$`, because it is not `${`: `echo tmp.$$` still prints a PID.

Use `$SRC_<GROUP>` for a *declared dep group*. It names a group, and its value is
the paths of that group, joined with spaces. `${read://x:y}` declares the edge
inline and is a single value.

In `env` and `runtime_env` only a **value** may hold a reference. A variable's
name may not, because the walk does not substitute map keys. The text of
`runtime_env` stays out of the def hash, but its reference is the same hashed edge
as anywhere else. So a variable in `runtime_env` with a `${read:}` still moves the
key when the producer's content changes. "Runtime only" describes the literal, not
a computed value.

heph never resolves an `env` that comes from a dep's `transitive`, because the walk
covers the target's own config. So heph refuses a reference of any kind there
(`${read:}`, `${src:}` or `${resource:}`) when it takes the spec of the target that
declares it.

**Does not ship yet:**

- `heph.core.read()` as a Starlark function. It would make references easier to
  find, and add no capability.
- `inspect deps` "via" lines and `inspect def --resolved`.
- References in the other OCI options: `build_args`, `labels`, `cache_from`. Most of
  the fields that could take a reference are there. They are also the cheapest to
  add, because none of them is in a `Hash` impl shared with a hot path.

## In a loaded plugin

A plugin's driver says of each option whether it takes a reference
(`SchemaField.deferred`), and gets the values with the run
(`RunRequest.templates`). A driver's own `String` decoder rejects nothing. It would
read `"${read://infra:role-arn}"` as a literal, and the target would run with the
reference text as the value. So where no option of a driver says `deferred`, heph
refuses the reference at parse, with an error that names the driver.

This also covers a driver that changes a field back from `Deferred<String>` to
`String`. A BUILD file with a reference then fails with an error, and does not
silently use the literal.

`Deferred<T>`'s `Hash` covers the option by its parts, and of a `${read:}` or a
`${src:}` only the word. The key's record of that input says which content fills
which place, so renaming a producer rebuilds nothing. A `String` hashes differently,
so a new type for an existing field moves the def hash of every target of that
driver.

`example/deferred/` is a package that shows this: two producers, a `bash` consumer
and an `exec` consumer. The `heph inspect hashin` runs in its README show that the
key derives from what the value was derived from, not from the string.
