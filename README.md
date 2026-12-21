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

# Contributing

Contributions are welcome: see [CONTRIBUTING.md](CONTRIBUTING.md).

# License

heph is source-available under the [PolyForm Shield License 1.0.0](LICENSE.md).
In short:

- You can use, modify and share it for free, at work included, for any purpose
  except providing a product that competes with heph.
- Offering a competing product built on heph, such as a repackaged or rebranded
  fork, needs a commercial license, even if the product is free. To ask for one,
  contact [@raphaelvigee](https://github.com/raphaelvigee).
- It comes as is, without any warranty or liability.

This summary is not the license; [LICENSE.md](LICENSE.md) is.
[NOTICE.md](NOTICE.md) has the copyright notice and lists the third-party code
under other licenses.
