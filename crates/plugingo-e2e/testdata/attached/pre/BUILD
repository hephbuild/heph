# A `pre_run` makes the test runners bash scripts. With $HEPH_TEST_WRAP set,
# the line moves the script into that directory, where the caller put a
# `./test_binary` that records its argv and runs the real one; with
# $HEPH_TEST_OUT set, the binary's stderr goes to a file there.
provider_state(
    provider = "go",
    test = {"pre_run": [
        'if [ -n "$HEPH_TEST_OUT" ]; then exec 2>"$HEPH_TEST_OUT/stderr"; fi',
        'if [ -n "$HEPH_TEST_WRAP" ]; then export HEPH_TEST_REAL="$PWD"; cd "$HEPH_TEST_WRAP"; fi',
    ]},
)
