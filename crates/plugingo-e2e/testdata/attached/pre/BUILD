# A `pre_run` turns the test runners into bash scripts. The two lines each read a
# variable that the test sets:
#
# - `$HEPH_TEST_OUT`: the stderr of the binary goes to a file in that directory.
# - `$HEPH_TEST_WRAP`: the script changes to that directory. The test put a
#   `./test_binary` there, which records its argv and runs the real binary.
provider_state(
    provider = "go",
    test = {"pre_run": [
        'if [ -n "$HEPH_TEST_OUT" ]; then exec 2>"$HEPH_TEST_OUT/stderr"; fi',
        'if [ -n "$HEPH_TEST_WRAP" ]; then export HEPH_TEST_REAL="$PWD"; cd "$HEPH_TEST_WRAP"; fi',
    ]},
)
