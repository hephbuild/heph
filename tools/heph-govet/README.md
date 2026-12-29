# heph-govet

The Go lint and format checker heph's go plugin runs for its `lint` and
`format` targets: golangci-lint's own linters, formatters, config loader and
processors, run one package at a time. See `docs/GO_LINT.md`.

## License

Copyright the heph authors.

heph-govet is licensed under the GNU General Public License, version 3 only
(GPL-3.0-only); the full text is in [`LICENSE`](LICENSE). It is GPL because it
links [golangci-lint](https://github.com/golangci/golangci-lint), which is
GPL-3.0.

This covers `tools/heph-govet` and the `heph-govet` binaries built from it, and
nothing else in this repository. heph itself runs heph-govet as a separate
program and does not link it; the GPL does not extend to it.

[`THIRD_PARTY_NOTICES`](THIRD_PARTY_NOTICES) lists every module the binary
links, with its version, its license and the license text. It is generated:
run `go generate` here after changing a dependency.
`TestThirdPartyNoticesMatchLinkedModules` fails while it is stale, and the
generator refuses a module whose license is not GPL-3.0-compatible.

### Source

heph-govet ships in the package of heph's go plugin, and wherever the binary
goes, these are in the same directory: `LICENSE`, `THIRD_PARTY_NOTICES` and
`source.tar.gz`. [`package.sh`](package.sh) makes it.

`source.tar.gz` is this directory as it was when the binary was built, which is
the corresponding source: its `go.mod` and `go.sum` pin the exact source of every
module it links. The same files are in <https://github.com/hephbuild/heph>.
