# Written to `<corpus>/go/BUILD` by `heph-bench corpus`.
#
# Declares the Go variant that every target of the generated corpus is built in.
# The go provider has no default variant: a package lists no build targets unless
# it, or a package above it, declares one. Without this file, a Tier B scenario
# matches no target in `go/`, builds nothing, and still exits 0.
#
# The platform is read when heph evaluates this file, not when the corpus is
# generated. So the same seed and parameters always give the same bytes, and one
# corpus works on every supported platform. Both functions return Go's names
# (`darwin`/`linux`, `arm64`/`amd64`).
#
# This file is not named `BUILD`, because it is in heph's own source tree. heph
# must read it as a package definition only where it is copied to.
provider_state(
    provider = "go",
    variants = {
        "host": {"goos": heph.core.os(), "goarch": heph.core.arch()},
    },
)
