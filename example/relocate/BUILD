target(
    name = "lib",
    driver = "bash",
    run = ["mkdir -p build/out && echo lib > build/out/lib.txt && echo notes > build/out/notes.md"],
    out = ["build/out/lib.txt", "build/out/notes.md"],
)
target(
    name = "conf",
    driver = "bash",
    run = ["echo conf > $OUT"],
    out = "app.conf",
)

# `dist` re-exports the files of `lib` at other paths. It copies nothing: no
# sandbox, no subprocess, and no cache entry of its own.
#
#   relocate/build/out/lib.txt   ->  release/lib.txt
#   relocate/build/out/notes.md  ->  release/README.md
#
# Paths are written from the workspace root, the package included.
# `heph inspect outputs //relocate:lib` prints the ones to match, and
# `heph inspect outputs //relocate:dist` the resulting ones.
target(
    name = "dist",
    driver = "relocate",
    dep = ":lib",
    strip_prefix = "relocate/build/out",
    prefix = "release",
    # Exact paths, moved on their own. The others follow the two above.
    rename = {"relocate/build/out/notes.md": "release/README.md"},
)

# With one file left, `rename` is just its new path.
target(
    name = "text",
    driver = "relocate",
    dep = ":lib",
    include = ["**/*.txt"],
    rename = "share/lib.txt",
)

# One tree out of several deps: a `relocate` each, and a `group` of them.
target(
    name = "etc",
    driver = "relocate",
    dep = ":conf",
    rename = "release/etc/app.conf",
)
target(
    name = "tree",
    driver = "group",
    deps = [":dist", ":etc"],
)
