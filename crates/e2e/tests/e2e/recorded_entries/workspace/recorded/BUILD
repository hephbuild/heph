# What the bash targets write is random: whoever reads an entry gets the
# recorded value, whoever builds again gets another one.
target(
    name = "text",
    driver = "bash",
    run = "echo text $RANDOM$RANDOM$RANDOM > $OUT",
    out = "text.txt",
)

target(
    name = "copy",
    driver = "exec",
    deps = {"in": ["//@heph/fs:file@f=recorded/input.txt"]},
    run = ["cp", "input.txt", "copy.txt"],
    out = "copy.txt",
)

target(
    name = "pair",
    driver = "bash",
    run = "echo left $RANDOM$RANDOM$RANDOM > $OUT_LEFT && echo right $RANDOM$RANDOM$RANDOM > $OUT_RIGHT",
    out = {"left": "left.txt", "right": "right.txt"},
)

target(
    name = "top",
    driver = "bash",
    deps = {"text": [":text"], "copy": [":copy"]},
    run = "cat $SRC_TEXT $SRC_COPY > $OUT && echo top $RANDOM$RANDOM$RANDOM >> $OUT",
    out = "top.txt",
)
