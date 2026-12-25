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

# Several targets moved the same way: `{package}` is each dep's own package, and
# `:etc` is a `group` of one `relocate` per package.
#
#   relocate/app.conf      ->  release/etc/relocate/app.conf
#   relocate/web/web.conf  ->  release/etc/relocate/web/web.conf
etc = heph.relocate.files(
    name = "etc",
    deps = [":conf", "//relocate/web:conf"],
    strip_prefix = "{package}",
    prefix = "release/etc/{package}",
)

# One tree out of targets that each move in their own way: a `group` of them.
target(
    name = "tree",
    driver = "group",
    deps = [":dist", etc],
)
