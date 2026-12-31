# A workspace where a build of the *whole graph* (`heph r build ./...`) could report a
# false `build_lib -> _golist` cycle. The codegen target is labelled `go_src`.
#
# With `go_codegen_root`, the `_golist` of every package runs the broad query
# `label(go_src) && //<root>/...`. That query calls `get_spec` on every sibling target
# to read its labels. `cmd/a` and `cmd/b` both import `shared`, so the `build_lib` of
# `shared` can be running for one of them when the query reaches it. If the query
# recorded that as an edge of the request DAG, it would close a FALSE cycle.
#
# A build of a single target never overlaps in that way, so it cannot show the problem.
provider_state(
    provider = "go",
    go_codegen_root = True,
)

# A codegen target labelled `go_src`. It generates a Go package one directory down.
target(
    name = "gen",
    driver = "bash",
    run = [
        "mkdir -p $(dirname $OUT)",
        "echo 'package genpb' > $OUT",
        "echo 'const GeneratedVar = \"hello\"' >> $OUT",
    ],
    out = "genpb/gen.go",
    labels = ["go_src"],
    codegen = "copy",
)

# Two release targets labelled `build`. The test's matcher (this label, in this
# package) selects BOTH and builds them at the same time. `shared:build_lib` can then
# be running for one of them while the `go_src` query of a sibling package reaches it.
# The false cycle needs that.
target(
    name = "a-dist",
    driver = "bash",
    run = "mv ${SRC} ${OUT}",
    deps = ["//cmd/a:build@v=host"],
    out = "dist/a",
    labels = ["build"],
)

target(
    name = "b-dist",
    driver = "bash",
    run = "mv ${SRC} ${OUT}",
    deps = ["//cmd/b:build@v=host"],
    out = "dist/b",
    labels = ["build"],
)
