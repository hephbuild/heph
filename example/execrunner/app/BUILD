# A small service, built in one environment and checked in another.
#
# The *build* toolchain and the *runtime* image are two different environments. Each
# one is a target, and each one is in the cache key of the targets that run in it.

# ── built under devenv ───────────────────────────────────────────────────────
#
# `jq`, `yq` and `$APP_CHANNEL` all come from the runner, so your machine needs none
# of them. The two targets do the same thing. `config_wrap` runs under
# `//execrunner:devenv_wrap`, and `config_session` under `//execrunner:devenv_session`.
#
# Delete the `runner =` line, and the target fails on its first command with
# `APP_CHANNEL: unbound variable`. Without the runner, nothing of the environment is
# there.
#
# heph hashes the variable with the rest of the captured environment, so an edit of
# `env` in devenv.nix rebuilds these targets.
target(
    name = "config_wrap",
    driver = "bash",
    runner = "//execrunner:devenv_wrap",
    deps = [glob("service.json")],
    run = [
        "jq --arg channel \"$APP_CHANNEL\" '. + {channel: $channel}' service.json > config.json",
        "yq -P '.' config.json > $OUT",
    ],
    out = "config.yaml",
)
target(
    name = "config_session",
    driver = "bash",
    runner = "//execrunner:devenv_session",
    deps = [glob("service.json")],
    run = [
        "jq --arg channel \"$APP_CHANNEL\" '. + {channel: $channel}' service.json > config.json",
        "yq -P '.' config.json > $OUT",
    ],
    out = "config.yaml",
)

# ── packaged ─────────────────────────────────────────────────────────────────

target(
    name = "dockerfile",
    driver = "textfile",
    # The base is `debian:stable-slim` and not `scratch`, because the check below runs
    # bash and grep in this image.
    #
    # `docker_build` sets the build arg `SRC_CFG` for the context group `cfg` below. It
    # holds the path of that group's file in the context, so the Dockerfile does not
    # need to know where heph staged the file.
    text = """FROM debian:stable-slim
ARG SRC_CFG
COPY ${SRC_CFG} /etc/billing/config.yaml
""",
    out = "Dockerfile",
)

target(
    name = "image",
    driver = "oci.docker_build",
    dockerfile = ":dockerfile",
    context = {"cfg": [":config_wrap"]},
    format = "docker",
)

# Puts the image in the local daemon under a fixed tag. `//execrunner:container` asks
# the daemon for the digest behind that tag.
target(
    name = "load",
    driver = "oci.load",
    image = ":image",
    tag = "heph-example-billing:dev",
)

# ── checked inside the image it ships in ─────────────────────────────────────
#
# Runs in the container, not on the host. It reads the config from the path that the
# service reads, in the filesystem that the service sees.
#
# It works on any host that has a docker daemon, macOS included. heph enters the
# container with `docker exec`, so nothing of heph has to run inside the image.
target(
    name = "smoke",
    driver = "bash",
    runner = "//execrunner:container",
    run = [
        "test -f /etc/billing/config.yaml",
        "grep -q 'channel: stable' /etc/billing/config.yaml",
        "echo ok > $OUT",
    ],
    out = "smoke.txt",
)
