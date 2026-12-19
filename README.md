# heph

heph is a build/task execution engine with a provider/driver plugin model. Targets are
isolated, side-effect-free, and content-addressed: declared inputs are hashed before
execution, so identical inputs hit the cache instead of re-running.

Documentation: https://hephbuild.github.io/docs

The vendor plugins heph releases are not built into the binary, and a workspace
lists each one it uses in `plugins:`. The table under "Plugins" in
[docs/CREDENTIALS.md](docs/CREDENTIALS.md#plugins) lists them, with a page each
under [docs/plugins/](docs/plugins/).

> ⚠️ **Under heavy development.** Breaking changes may arise at any time.

# Developer setup

Install devenv: https://devenv.sh/getting-started/

## RustRover

Build the devenv

    devenv build

Toolchain location:

    echo "$(pwd)/.devenv/profile/bin"

Standard library:

    devenv shell 'echo $RUST_SRC_PATH'
