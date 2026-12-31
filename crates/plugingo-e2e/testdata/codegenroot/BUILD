# This package is the codegen *root* of the go provider. A codegen target writes
# generated Go into a *sub*-package (`genpb/`), as `buf generate` does into a
# `gen/...` tree.
provider_state(
    provider = "go",
    go_codegen_root = True,
)

# A codegen target labelled `go_src`. Its output is a Go *package* one directory
# down (`genpb/gen.go`). Other first-party packages import it as
# `codegenroot/genpb`.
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
