# Exec runners: two environments that targets can run in, a devenv and a container.
#
# A runner is a target whose output is a `runner.json`. Another target names one, as
# in `runner = "//execrunner:devenv_wrap"`. Its command then runs in that environment
# and not directly on the host. See docs/EXEC_RUNNERS.md.
#
# A runner is a hashed dependency of each target that uses it. When the environment
# changes, for example with a new devenv.lock or a rebuilt image, the targets that run
# in it build again. That is why the environment is a target.

# ── the build environment ────────────────────────────────────────────────────
#
# It has `jq` and `yq-go`, from nixpkgs. It needs `devenv` on PATH. The first
# evaluation is slow, because nix fetches the packages. Later ones are fast.
#
# `mode = "wrap"` captures the environment once and runs targets locally with it.
# There is no devenv process per target, and no target waits for a shell evaluation.
#
# `mode = "session"` holds one devenv shell open for the build and runs targets inside
# it. Use it when the environment is more than variables: services that devenv starts,
# or state under `.devenv/`.
target(
    name = "devenv_wrap",
    driver = "devenv.runner",
    mode = "wrap",
    # The files that define the environment. An edit of one makes the runner build
    # again. The fingerprint does NOT come from them, because devenv.nix can import
    # files that nobody declared. It comes from the environment itself.
    deps = [glob("devenv.*")],
)
target(
    name = "devenv_session",
    driver = "devenv.runner",
    mode = "session",
    # The files that define the environment. An edit of one makes the runner build
    # again. The fingerprint does NOT come from them, because devenv.nix can import
    # files that nobody declared. It comes from the environment itself.
    deps = [glob("devenv.*")],
)

# ── the runtime environment ──────────────────────────────────────────────────
#
# The image that the service ships in. A check can run in it, and not on the
# developer's machine. It needs a docker daemon.
#
# `image` names the `oci.load` target that puts the image in the daemon. The runner
# depends on that target and asks the daemon for the digest of the loaded image. A
# rebuilt image has another digest, so everything that ran in it builds again.
target(
    name = "container",
    driver = "oci.runner",
    image = "//execrunner/app:load",
)
