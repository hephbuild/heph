# Deferred values: a driver option whose value is computed by another target.
#
# Without a reference, the value of a driver option is a literal in the BUILD file.
# But the value often belongs somewhere else: a role ARN in the Terraform that created
# the role, a registry per environment, a version in a release process. A copy in the
# BUILD file is a second place that someone must keep in sync.
#
# Bazel, Gradle, Buck2, Pants and Nix pass a computed value as a bare string, so its
# producer never becomes a node of the graph. That has three results:
#
# - The producer must run again on every build. That is why each of them documents
#   some version of "only use fast commands here".
# - The cache key can only hash the string or leave it out.
# - The answer to "why did this rebuild?" stops at the string.
#
# Here the producer is a node. Try:
#
#   heph run //deferred:image
#   heph inspect hashin //deferred:image       # note the hash
#   # edit deferred/version, inspect again     # the hash changed
#   # edit deferred/notes,   inspect again     # the hash did not change

# ── the value's owner ────────────────────────────────────────────────────────
#
# An ordinary target. It declares the files that define the value, so it runs again
# only when one of them changes. That is possible because the producer is a node.
#
# `notes` is in `deps` too, but the output does not depend on it, on purpose. An edit
# of `notes` runs this target again and invalidates nothing that depends on it. With
# only a string and no edge, heph could not do that.
target(
    name = "version",
    driver = "bash",
    deps = {"v": [file("version")], "notes": [file("notes")]},
    out = "version.txt",
    run = ["tr -d '\\n' < $SRC_V > $OUT"],
)

target(
    name = "registry",
    driver = "bash",
    deps = [file("registry")],
    out = "registry.txt",
    run = ["tr -d '\\n' < $SRC > $OUT"],
)

# ── the consumer ─────────────────────────────────────────────────────────────
#
# An option may mix literal text and references, and may name more than one producer.
# This target uses `bash`, because a shell can write a string into a file. A `bash`
# script takes references too: heph reads a `${...}` only when its argument is an
# absolute address. `${src:0:3}` stays bash, and `$$` stays a PID.
#
# heph substitutes the value, and does not quote it. The value becomes part of a shell
# program. If a producer writes `$(rm -rf /)`, bash runs it. Those bytes may also come
# from the shared remote cache. In the `exec` target below, nothing parses the value.
target(
    name = "image",
    driver = "bash",
    out = "image.txt",
    run = 'printf "%s" "${read://deferred:registry}/app:${read://deferred:version}" > $OUT',
)

# ── the other kind: a path, not the contents ─────────────────────────────────
#
# `${src://pkg:name}` is the path of a producer's artifact in the sandbox. It works in
# the argv of an `exec` target, and it needs no `deps` entry.
#
# This target is `exec`, so there is no shell. heph gives the path to `cp` as one argv
# element, and nothing parses it. `$SRC_<GROUP>` cannot do this, because only a shell
# expands it.
#
# The edge is like one from `deps`: heph hashes the artifact and stages it. There is
# one difference, on purpose: the `transitive` env and tools of the producer do NOT
# follow, because a path expression asks only for a path. To get the environment too,
# use an ordinary `deps` entry.
target(
    name = "version-copy",
    driver = "exec",
    out = "version.copy",
    run = ["cp", "${src://deferred:version}", "version.copy"],
)

# ── what is refused, and why ─────────────────────────────────────────────────
#
# A reference never changes which targets exist, only what a target does. So heph
# refuses one in everything that decides the graph or a target's identity: `deps`,
# `tools`, `runner`, `out`, `name`, a glob or an address filter. Otherwise heph
# would have to build a target to evaluate a BUILD file or to answer `heph query`.
#
# Uncomment this target, and heph tells you where the value belongs:
#
# target(name = "no", driver = "bash", out = "${read://deferred:version}", run = "true")
#
# This one works. A `bash` script takes references too. heph reads a `${...}` only
# when its argument is an absolute address, so `${src:0:3}` and `$$` stay bash:
#
# target(name = "also-ok", driver = "bash", out = "v.txt", cache = False,
#        run = 'printf "%s" "${read://deferred:version}" > $OUT')
