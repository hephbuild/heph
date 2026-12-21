# Contributing to heph

Contributions are welcome, from individuals and from companies.

1. For anything larger than a small fix, open an issue first so we can agree on
   the approach.
2. Set up the [development environment](#development-environment).
3. Make the change, with a test, and run `lint` in the devenv shell.
4. Open a pull request against `master` on
   [hephbuild/heph](https://github.com/hephbuild/heph) and accept the
   [Contributor License Agreement](CLA.md) by checking its box.

All contributions are made in public, through pull requests on GitHub. Patches
sent privately are not accepted.

## Development environment

[Install devenv](https://devenv.sh/getting-started/), then:

```sh
devenv shell              # the Rust toolchain and every other tool
gen                       # generate the protobuf bindings; rerun after a .proto change
cargo build
cargo test -p <crate>     # the tests of the crate you changed
lint                      # clippy and format checks, as CI runs them
```

CI runs the full test suite on every push.

### RustRover

Run `devenv build`, then point RustRover at:

- the toolchain: `echo "$(pwd)/.devenv/profile/bin"`
- the standard library: `devenv shell 'echo $RUST_SRC_PATH'`

## Licensing of contributions

heph is published under the [PolyForm Shield License 1.0.0](LICENSE.md), and
commercial licenses are available separately. The CLA lets your work be part of
both. You keep the copyright in what you contribute.

A pull request can't be merged until its author has accepted the CLA. If you
contribute as part of your job, check that your employer allows it.
