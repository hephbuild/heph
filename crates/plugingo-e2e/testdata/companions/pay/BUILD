provider_state(
    provider = "go",
    test = {
        "env": {"FROM_ENV": "env"},
        "runtime_env": {"FROM_RUNTIME_ENV": "runtime_env"},
        "pass_env": ["COMPANION_PASS"],
        "runtime_pass_env": ["COMPANION_RUNTIME_PASS"],
    },
)

# A test data dep: `:test` and its companions get it through `label(go_test_data)`.
target(
    name = "data",
    driver = "bash",
    run = "printf payload > $OUT",
    out = "data.txt",
    labels = ["go_test_data"],
)
