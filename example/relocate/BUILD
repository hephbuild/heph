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

# `dist` gives the files of `lib` other paths. It copies nothing: it has no sandbox,
# no subprocess and no cache entry of its own.
#
#   relocate/build/out/lib.txt   ->  release/lib.txt
#   relocate/build/out/notes.md  ->  release/README.md
#
# Write every path from the workspace root, with the package in it.
# `heph inspect outputs //relocate:lib` prints the paths to match, and
# `heph inspect outputs //relocate:dist` prints the new ones.
target(
    name = "dist",
    driver = "relocate",
    dep = ":lib",
    strip_prefix = "relocate/build/out",
    prefix = "release",
    # Each exact path here gets its own new path. The other files follow
    # `strip_prefix` and `prefix`.
    rename = {"relocate/build/out/notes.md": "release/README.md"},
)

# `include` leaves one file here, so `rename` can be only its new path.
target(
    name = "text",
    driver = "relocate",
    dep = ":lib",
    include = ["**/*.txt"],
    rename = "share/lib.txt",
)

# Moves the files of several targets in the same way. `{package}` is the package of
# each dep, and `:etc` is a `group` of one `relocate` per package.
#
#   relocate/app.conf      ->  release/etc/relocate/app.conf
#   relocate/web/web.conf  ->  release/etc/relocate/web/web.conf
etc = heph.relocate.files(
    name = "etc",
    deps = [":conf", "//relocate/web:conf"],
    strip_prefix = "{package}",
    prefix = "release/etc/{package}",
)

# Makes one tree from targets that each move their files in their own way: a `group`
# of those targets.
target(
    name = "tree",
    driver = "group",
    deps = [":dist", etc],
)
