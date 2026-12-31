# The `jq` plugin

This plugin takes a value out of a JSON file with [jq](https://jqlang.org). It is also
the example of a plugin written in Starlark. It has a manifest, one function, and the
released binary of another project, pinned by checksum. jq itself comes from its own
release, and heph downloads it when a target first runs it.

## Install

```
heph tool plugin add https://github.com/hephbuild/heph-artifacts-v1/releases/download/<version>/plugin-jq.json
```

`<version>` is a heph release: every release publishes the plugin.

## Use

`heph.jq.jq_value(name, src, spec)` declares a target that runs the filter
`spec` over `src`, and returns its address. In `app/BUILD`:

```python
heph.jq.jq_value(name = "version", src = "package.json", spec = ".version")

target(
    name = "tag",
    driver = "bash",
    env = {"VERSION": "${read://app:version}"},
    run = "echo v$VERSION > $OUT",
    out = "tag.txt",
)
```

`src` is a file of the package, or an address: `file()`'s, `glob()`'s or a
target's. `${read://pkg:name}` puts the value in another target's option
([Deferred values](../../docs/DEFERRED_VALUES.md)).

A field that is not there gives the text `null`, and the target succeeds. Write
`.version // error("no version")` to make it fail.

## Develop

Name the checked-in manifest in a workspace's `.hephconfig`. An edit shows on
the next run:

```yaml
plugins:
  - path: <heph checkout>/plugins/jq/plugin.json
```

`heph tool plugin check plugins/jq` checks it, and
`crates/e2e/tests/e2e/jq_plugin.rs` tests it.
[Authoring a Starlark plugin](../../docs/PLUGINS.md#authoring-a-starlark-plugin)
explains the rest.
