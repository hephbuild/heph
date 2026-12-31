# ONLY `//cmd` declares the `release` variant. A build of `//cmd:build@v=release` puts
# `vp=cmd` on the `//lib` dependency. `cmd` is a sibling of `lib`, so no ancestor of
# `lib` declares `release`. The variant must therefore resolve from the declaration in
# this package (`states_at`).
provider_state(
    provider = "go",
    variants = {"release": {"goos": "linux", "goarch": "amd64"}},
)
