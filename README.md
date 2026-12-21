<p align="center">
  <a href="https://hephbuild.github.io">
    <picture>
      <source media="(prefers-color-scheme: dark)" srcset="docs/assets/banner-dark.svg">
      <img src="docs/assets/banner-light.svg" alt="heph: Build once. Trust the cache." width="100%">
    </picture>
  </a>
</p>

<p align="center">
  <a href="https://hephbuild.github.io/docs"><b>Docs</b></a> ·
  <a href="https://hephbuild.github.io/docs/guides/first-build">First build</a> ·
  <a href="https://hephbuild.github.io/playground">Playground</a> ·
  <a href="https://hephbuild.github.io/docs/reference/cli">CLI reference</a> ·
  <a href="CONTRIBUTING.md">Contributing</a>
</p>

<p align="center">
  <a href="https://github.com/hephbuild/heph/actions/workflows/heph.yml?query=branch%3Amaster"><img src="https://github.com/hephbuild/heph/actions/workflows/heph.yml/badge.svg?branch=master" alt="CI status"></a>
  <a href="LICENSE.md"><img src="https://img.shields.io/badge/license-PolyForm%20Shield%201.0.0-2d5bff" alt="License: PolyForm Shield 1.0.0"></a>
</p>

**heph is a build system and task runner for repositories of any language.** You
describe targets and what they depend on. heph hashes each target's inputs, runs
what changed in a sandbox, in parallel, and takes everything else from the cache.

> [!WARNING]
> heph v1 is in alpha and under heavy development. Expect breaking changes.

## Install

```sh
curl -fsSL https://hephbuild.github.io/install.sh | sh
```

heph runs on Linux (x86_64 and arm64) and macOS (Apple silicon).

## Quick start

Create a `.hephconfig` at the root of your repository:

```yaml
plugins:
  - builtin: buildfile
  - builtin: bash
```

Then declare two targets in `hello/BUILD`. The second one consumes the output of
the first:

```python
greeting = target(
    name = "greeting",
    driver = "bash",
    run = "echo 'hello world' > $OUT",
    out = "greeting.txt",
)

target(
    name = "shout",
    driver = "bash",
    deps = {"msg": greeting},
    run = "tr a-z A-Z < $SRC_MSG > $OUT",
    out = "shout.txt",
)
```

Run it, and print what it produced:

```console
$ heph run //hello:shout --cat-out
HELLO WORLD
```

Run it again and both targets come from the cache. Edit `greeting`, and heph
rebuilds only what depends on it.

## Why heph

- **A cache keyed on inputs.** A target's sources, dependencies, tools and
  definition make up its key. If none of them changed, it doesn't run.
- **Sandboxed targets.** Each target runs in its own directory, with only the
  inputs and tools it declared. A forgotten dependency fails the build rather than
  quietly producing a stale result.
- **One cache for the whole team.** Share results between laptops and CI through
  S3, Google Cloud Storage, Azure or plain HTTP.
- **The same commands on Linux and macOS.** heph ships 64 POSIX utilities, so `cp`
  or `install` in a target doesn't depend on the host's version.
- **BUILD files you can program.** They are written in Starlark, a small
  Python-like language, with functions, `load()` and a language server for your
  editor.
- **More than builds.** Tests, linters, code generation, container images and dev
  servers live in the same graph.
- **Made to be debugged.** Open a shell in any target's sandbox, follow its log,
  or ask what depends on it. Most commands have `--json` output for scripts and
  agents.

## Everyday commands

| Command | What it does |
|---|---|
| `heph run //app:server` | Build a target and everything it needs |
| `heph run test //...` | Run every target labelled `test` |
| `heph run //app:server --shell` | Open a shell in the target's sandbox |
| `heph query -e '//app/... && label(test)'` | List the targets an expression matches |
| `heph inspect deps //app:server` | Show what a target depends on |
| `heph inspect revdeps //lib:core` | Show what depends on a target |
| `heph log -f //app:server` | Follow a target's log |
| `heph session list` | See the heph runs going on in other terminals |
| `heph validate` | Check that every target in the workspace resolves |

## Plugins

Nearly everything heph does comes from a plugin.

- **Built in:** running commands (`exec`, `bash`), BUILD files, HTTP downloads,
  archives, templates, and tools from Nix.
- **Released alongside heph**, and added to `.hephconfig` when you need them:

  | Plugin | Adds |
  |---|---|
  | [Go](https://hephbuild.github.io/docs/plugins/go) | Build, test and lint targets generated from your Go packages |
  | [OCI](docs/plugins/oci.md) | Building, pulling and pushing container images |
  | [devenv](https://hephbuild.github.io/docs/plugins/devenv) | Running targets inside a devenv shell |
  | [GitHub](docs/plugins/gh.md) | Release assets, credentials and live build reports on pull requests |
  | [AWS](docs/plugins/aws.md), [Google Cloud](docs/plugins/gcp.md), [Azure](docs/plugins/azure.md) | Cloud credentials and remote caches |
  | [Kubernetes](docs/plugins/k8s.md) | Cluster credentials |

## Editors and agents

- [VS Code extension](https://github.com/hephbuild/heph-vscode)
- [JetBrains plugin](https://github.com/hephbuild/heph-jetbrains)
- [Any editor with LSP support](https://hephbuild.github.io/docs/guides/editor-setup)
- [Claude Code plugin](https://hephbuild.github.io/docs/guides/claude-code-plugin),
  and an [llms.txt](https://hephbuild.github.io/llms.txt) for other agents

## Telemetry

heph reports anonymous usage data, such as which command ran and how often the
cache hit. It never sends target names, file paths or flag values. It is on by
default; to turn it off, set `HEPH_DISABLE_TELEMETRY=1` or add this to
`.hephconfig`:

```yaml
telemetry:
  enabled: false
```

[docs/TELEMETRY.md](docs/TELEMETRY.md) lists everything that is collected.

## Contributing

Bug reports, ideas and pull requests are welcome. [CONTRIBUTING.md](CONTRIBUTING.md)
covers the development setup and the contributor agreement.

## License

heph is source-available under the [PolyForm Shield License 1.0.0](LICENSE.md).
In short:

- You can use and modify it for free, at work included, for any purpose except
  providing a product that competes with heph. You can also share unchanged copies
  for free, contribute to it, and write and sell plugins for it.
- You need a commercial license to provide a product that competes with heph, such as
  a rebranded fork or a hosted heph, even if it's free. If you're not sure, or want a
  license, contact [@raphaelvigee](https://github.com/raphaelvigee).
- It comes as is, without any warranty or liability.

This summary is not the license; [LICENSE.md](LICENSE.md) is.
[NOTICE.md](NOTICE.md) has the copyright notice, permissions beyond the license, and
the third-party code under other licenses.
