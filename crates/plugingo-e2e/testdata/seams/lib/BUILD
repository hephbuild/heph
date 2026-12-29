# A source of the package itself: its address reaches `_golist` by the source map.
target(
    name = "gen",
    driver = "bash",
    run = ["printf 'package lib\\n\\nconst place = \"NAME\"\\n' > $OUT"],
    out = "place.go",
    labels = ["go_src"],
    codegen = "copy",
)
