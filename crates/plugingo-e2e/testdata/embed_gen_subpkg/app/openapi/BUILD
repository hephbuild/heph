# Real repositories have this layout. The codegen root and the generator are in the
# *sub*-package that holds the generated asset. The Go package that embeds the asset
# is the PARENT (`app`). The generated file is `app/openapi/openapi_gen.yaml`. That
# path is inside the tree of `app`, so `tree_output(app)` matches it.
provider_state(
    provider = "go",
    go_codegen_root = True,
)

target(
    name = "openapi-build",
    driver = "bash",
    run = ["echo 'openapi: generated' > $OUT"],
    out = "openapi_gen.yaml",
    codegen = "copy",
    labels = ["codegen", "go_src"],
)
