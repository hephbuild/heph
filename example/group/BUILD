target(
    name = "t1",
    driver = "bash",
    run = ["echo t1 > $OUT"],
    out = "t1.txt",
)
target(
    name = "t2",
    driver = "bash",
    run = ["echo t2 > $OUT"],
    out = "t2.txt",
)

# `g` collects t1 and t2 under one name. It is inlined into whoever depends on
# it and never executes. To give files other paths, see //relocate.
target(
    name = "g",
    driver = "group",
    deps = [":t1", ":t2"],
)
