# The `release` variant is declared ONLY here at //cmd. Building
# //cmd:build@v=release threads vp=cmd onto the //lib dependency, whose own
# ancestry does not contain `release` (cmd is a sibling) — so it must resolve
# from this package's own declaration (states_at).
provider_state(
    provider = "go",
    variants = {"release": {"goos": "linux", "goarch": "amd64"}},
)
