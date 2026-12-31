# Generates an embedded asset with the Go tool of this workspace. The label
# `go_embed_src` keeps the asset out of `_golist`, so the compile must resolve it
# through its `embed_src` deps.
target(
    name = "openapi_gen",
    driver = "bash",
    run = [
        "mkdir -p $(dirname $OUT)",
        "$TOOL_GEN > $OUT",
    ],
    out = "openapi/openapi_gen.yaml",
    tools = {"gen": ["//tool:build@v=host"]},
    labels = ["go_embed_src"],
    codegen = "copy",
)
