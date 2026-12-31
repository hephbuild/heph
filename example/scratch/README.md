# Scratch caches

A **scratch** is a directory that a target keeps between runs: a compiler cache, a
download cache, an index. Everything else that heph gives a target is hermetic: the
target has declared inputs and declared outputs, and heph deletes the sandbox. A
scratch is the deliberate exception.

One rule makes it safe:

> A target's outputs must be identical whether its scratch is warm, cold, or
> absent.

A scratch may only make a target **faster**. It is never hashed, so it never
invalidates anything. If you change a scratch, heph rebuilds nothing. If you delete
one, you lose only time.

## Run it

```sh
heph run //scratch:fetch          # "downloading..."
heph run --force //scratch:fetch  # "cache hit"
```

The second command needs `--force`. Without it, the run is an ordinary cache hit and
never reaches the sandbox. A scratch does not change a target's key, so it never makes
heph run a target again.

## Prove the contract

Do this on your own targets too:

```sh
heph inspect hashout //scratch:fetch
heph --no-scratch inspect hashout //scratch:fetch
```

Both commands must print the same hash. If they do not, the target depends on state
from an earlier run and is broken. `--no-scratch` gives every scratch a fresh, **empty**
directory and does not touch the stored one. It implies `--force`, because without a
rebuild the audit would only repeat the cached answer.

The directory exists and its environment variable is set, as in an ordinary run. A
target that reads `$MYCACHE` therefore runs cold and does not fail under `set -u`.

## Look at them

```sh
heph tool scratch ls                        # what exists, how big, which lineage
heph tool scratch head //scratch:downloads  # why a build was cold
heph tool scratch rm //scratch:downloads    # drop one; always safe
heph tool gc --scratch-max-size 20GiB       # sweep by size and age
```

`head` is the most useful one. It prints every lineage that a build would look at, in
order, and what each one holds. It answers "why did my branch start cold?". The
directory itself cannot answer that, because the answer is what heph did *not* find.

## The three shapes

| target | shape | why |
|---|---|---|
| `downloads` | **no `path`**, portable, `remote = True` | Try this shape first. Nothing is mounted, so no output can collect it and it can hide no dependency. Downloaded bytes are the same everywhere, so it has no `version`. |
| `objcache` | mounted, `shared`, `version` holds the host | Compiled objects depend on the machine, so `version` says so. `shared` states that the tool is safe under concurrent use. Use it only if that is true of the tool. |
| `index` | `exclusive` (the default) | Most tools assume that they own their cache directory. heph runs the targets that reference it one at a time, across processes too. The cost is that those targets do not run in parallel. |

## `version` is the whole identity

Two declarations share a directory if and only if they have the same address and the
same `version`. heph adds nothing of its own, not even your OS or architecture. It
cannot know whether your cache depends on them. A fixed guess also could not express a
toolchain release or a target triple.

```python
version = heph.core.os() + "/" + heph.core.arch()   # host-specific
version = goos + "/" + goarch + "/" + go_version    # target-specific
version = ""                                        # portable (the default)
```

The default is portable. This is the *less* safe choice, on purpose, so say what your
cache depends on.

## Sharing through a remote cache

With a remote cache configured, `remote = True` shares a scratch between machines. A
build that starts cold pulls it automatically. Only an explicit command publishes it,
so a build never pushes as a side effect:

```sh
heph tool scratch push --all --producer "$CI_RUN_ID"   # CI, as its last step
heph tool scratch pull --all                           # warm a machine early
```

Each branch has its own lineage. If a branch has none yet, heph uses that of its base.
Configure this with `scratch.scope` / `scratch.restoreScopes` in `.hephconfig`. A fresh
CI runner for a PR then gets `master`'s cache, and the workflow needs no step for it.
