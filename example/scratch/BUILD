# Scratch caches: a directory that a target keeps between runs.
#
# Everything else that heph gives a target is hermetic: the target has declared inputs
# and declared outputs, and heph deletes the sandbox. A scratch is the deliberate
# exception. It is a named directory that heph keeps and never hashes. Every target
# that references it shares it.
#
# One rule makes it safe: **a target's outputs must be identical whether its scratch
# is warm, cold, or absent.** A scratch may only make a target faster. To check a
# target, compare the hashes that these two commands print:
#
#   heph inspect hashout //scratch:fetch
#   heph --no-scratch inspect hashout //scratch:fetch
#
# If they differ, the target depends on state from an earlier run and is broken.
#
# A scratch is never hashed, so it never invalidates anything. If you change one, heph
# rebuilds nothing. If you delete one, you lose only time.

# ── 1. a download cache ──────────────────────────────────────────────────────
#
# Try this shape first: **no `path`**. heph does not put the directory in the sandbox.
# The target finds it through the environment variable, which most tools support.
#
# Nothing is mounted, so no output glob can collect the directory, and it can hide no
# dependency.
#
# There is no `version`, which says that the cache is portable: downloaded bytes are
# the same on every machine. With `remote = True`, CI can publish the cache and a
# laptop can pull it.
target(
    name = "downloads",
    driver = "scratch",
    env = "DOWNLOAD_CACHE",   # the variable consumers read the path from
    access = "shared",        # concurrent readers/writers are fine here
    remote = True,            # may go to a remote cache; see the README
    max_size = "2GiB",        # over this, heph drops the whole cache
)

# A target that "fetches" something. A second run finds it in the cache. That run needs
# `--force`, because without it heph uses the cached output and runs nothing.
#
# The target does not fail when the cache is empty, and it writes the same
# `payload.txt` in both cases. That is all that the rule asks for.
target(
    name = "fetch",
    driver = "bash",
    scratch = ["//scratch:downloads"],
    out = "payload.txt",
    run = [
        'if [ -f "$DOWNLOAD_CACHE/payload" ]; then',
        '  echo "cache hit"',
        'else',
        '  echo "downloading..."',
        '  echo "the payload" > "$DOWNLOAD_CACHE/payload"',
        'fi',
        # The output has the same bytes on a hit and on a miss, so the target keeps
        # the rule. `--no-scratch` checks that.
        'cp "$DOWNLOAD_CACHE/payload" $OUT',
    ],
)

# ── 2. a compiler cache, shared ──────────────────────────────────────────────
#
# The address and `version` are the *whole* identity of a cache. heph adds nothing of
# its own, so if the contents depend on the machine, `version` must say so. These are
# compiled objects, so `version` holds the host OS and architecture. Otherwise a Linux
# CI runner and a macOS laptop would use one cache, and each would find objects that
# it cannot use.
#
# `access = "shared"` states that the tool is safe under concurrent use, as a Go build
# cache or ccache is. It does not make the tool safe. If the statement is wrong, two
# targets can corrupt the cache.
objcache = target(
    name = "objcache",
    driver = "scratch",
    path = ".cache/obj",      # mounted here, for a tool that wants a location
    env = "OBJCACHE",
    access = "shared",
    version = heph.core.os() + "/" + heph.core.arch(),
)

# Two targets that share one cache. Build them together with `heph run //scratch:...`.
# They can run at the same time, because `shared` says that this is safe.
def compile(name, src):
    target(
        name = name,
        driver = "bash",
        scratch = [objcache],
        out = name + ".o",
        run = [
            'key=$(echo "%s" | cksum | cut -d" " -f1)' % src,
            'if [ -f "$OBJCACHE/$key" ]; then',
            '  echo "%s: cached"' % name,
            'else',
            '  echo "%s: compiling"' % name,
            '  echo "compiled %s" > "$OBJCACHE/$key"' % src,
            'fi',
            'cp "$OBJCACHE/$key" $OUT',
        ],
    )

compile("lib_a", "a.src")
compile("lib_b", "b.src")

# ── 3. a cache for a tool that is not concurrency-safe ───────────────────────
#
# `exclusive` is the default, because most tools assume that they own their cache
# directory. heph runs the targets that reference this cache one at a time. It holds a
# lock for the whole run, which separate `heph` processes on the same machine respect
# too.
#
# The cost is that those targets do not run in parallel with each other. Use `shared`
# only when the documentation of the tool says that it is safe.
target(
    name = "index",
    driver = "scratch",
    env = "INDEX_DIR",
    access = "exclusive",
)

def indexed(name):
    target(
        name = name,
        driver = "bash",
        scratch = ["//scratch:index"],
        out = "n.txt",
        run = [
            # `mkdir` fails if the directory exists, so it fails if another target
            # uses the cache now. Under `exclusive`, that cannot happen.
            'mkdir "$INDEX_DIR/lock" || { echo "OVERLAPPED" >&2; exit 1; }',
            'echo "%s" >> "$INDEX_DIR/log"' % name,
            'rmdir "$INDEX_DIR/lock"',
            'wc -l < "$INDEX_DIR/log" | tr -d " " > $OUT',
        ],
    )

indexed("index_one")
indexed("index_two")
