# Notice

Required Notice: Copyright 2022-2026 Raphaël Vigée (https://github.com/hephbuild/heph)

Licensor Line of Business: heph build system (https://github.com/hephbuild/heph)

heph is licensed under the [PolyForm Shield License 1.0.0](LICENSE.md). The
licensor is Raphaël Vigée, who holds the copyright in heph and the rights that
contributors grant under the [CLA](CLA.md), so doesn't need this license and can
offer heph under other terms.

## Additional permissions

The licensor also permits each of these, even where it would otherwise count as
providing a product that competes with heph:

- using heph, with or without your own changes, within your company, including to
  build, test and release your own products, as long as they don't compete with
  heph;
- sharing complete copies of heph, in source or compiled form, without charging for
  heph itself, under its own name and license, changed only as needed to build,
  package or install it, for example in a package repository, a mirror, a container
  image or a development environment;
- publishing the source code of your changes, under heph's license, to contribute
  them or to share them with other users, as long as you don't offer the result
  under another name or as a product of your own;
- providing plugins, extensions, integrations or build definitions for use with
  heph, for free or for a price, even if they contain the parts of heph meant for
  writing them, such as its plugin SDK;
- helping others set up, configure or use their own copies of heph, whether or not
  they pay you; and
- providing general-purpose computing, hosting or continuous-integration services on
  which your customers run their own copies of heph, as long as you don't offer heph
  as a feature of your service.

The licensor claims no rights in what heph produces from your own inputs, even when
that output includes small pieces of heph, such as generated code.

## Other versions

The licensor may offer other versions of heph under different terms. That doesn't
change your license for a version you received under these terms.

The earlier Go implementation, on `v0` and the other branches that carry an MIT
`LICENSE.md`, is under that license.

## Third-party code

Only the directories listed here are under a different license, including heph's
own changes in them:

- `crates/vendored-starlark-lsp`: Apache-2.0, from
  [starlark-rust](https://github.com/facebook/starlark-rust). Its `NOTICE` lists
  what heph changed.
- `tools/heph-govet`: GPL-3.0-only, because it links
  [golangci-lint](https://github.com/golangci/golangci-lint). It is a separate
  program that heph runs. Its `THIRD_PARTY_NOTICES` lists every module it links.

heph's dependencies keep their own licenses.
