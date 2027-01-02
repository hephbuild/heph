# Plugins

A plugin is a **manifest**: a JSON file that gives

- the plugin's name and version;
- the files it ships (`assets`);
- which file serves which component (`entries`);
- the **host** that runs each entry.

Every plugin that is not compiled into heph has this one shape, in whatever
language it is written:

- A **native** plugin is a cdylib. The engine's own host, `core.native`, runs it.
- A **Starlark** plugin is a tree of `.star` files. The host of the builtin
  `buildfile` plugin, `buildfile.starlark`, runs it. Its public `def`s become
  `heph.<plugin>.<fn>`. BUILD files call these functions to declare targets on
  drivers that already exist. A team writes a common setup once, and every
  package uses it with one call.
- A plugin can also run on a host that **another plugin** provides. It is then
  written in whatever that host reads. See
  [A plugin on another plugin's host](#a-plugin-on-another-plugins-host).

A user installs every kind the same way, with one `plugins:` entry in
`.hephconfig`. The entry names the manifest by `url:` (with its `checksum:`) or
by `path:`. The manifest names the hosts, and the user never does.

A Starlark plugin contributes **functions only**. Providers, drivers, hooks,
runners, credential presenters and sources, and remote cache backends come from
native plugins.

Where the code lives:

| What | Where |
| --- | --- |
| Manifest parser, relative urls, plugin paths | `crates/engine/src/engine/plugin_load/manifest.rs` (+ `manifest/`), `crates/model/src/plugin_path.rs` |
| Loading: checks, start-up fetch, hosts, registration | `crates/engine/src/engine/plugin_load.rs`, `plugin_host.rs` |
| The plugin store | `crates/plugin-store` |
| `//@heph/plugin` asset targets and `ctx.asset` | `crates/engine/src/engine/plugin_files.rs` (+ `plugin_files/`) |
| What a host is (`PluginHost`) and reads a plugin's files from (`PluginAssets`) | `crates/plugin-runtime/src/host.rs` |
| What a plugin contributes (`PluginParts`, its hosts included) and is given (`PluginInit`) | `crates/plugin-runtime/src/parts.rs` |
| The `buildfile.starlark` host, one of the `buildfile` plugin's parts (`plugin_parts`) | `crates/plugin-buildfile/src/pluginbuildfile/scripted.rs` (+ `scripted/`) |
| `pack` | `crates/engine/src/engine/plugin_load/pack.rs` |
| The CLI | `src/commands/tool/plugin/` |
| The SDK side: `plugin_file`; `CreateCx`; its `assets` | `crates/plugin-sdk/src/files.rs`; `serve/config.rs` and `serve/assets.rs` beside it |
| What the SDK and heph's side share: `PluginTree`, `ComponentKind`, and what the author of a host writes against (`Adapter`) | `crates/host-api` |
| heph's own native plugins | `crates/plugin-<name>-cdylib`, each with its `plugin.json` |

This doc is about what a plugin is, how to publish and install it, and the files
it ships. Two other docs cover the rest:

- [PLUGIN_FUNCTIONS.md](PLUGIN_FUNCTIONS.md): how to write and call a function,
  and how to keep it pure.
- [PLUGIN_PROTOCOL.md](PLUGIN_PROTOCOL.md): how heph and a native plugin talk,
  and how to add to that.

## The manifest

This is a Starlark plugin, as `heph tool plugin pack` publishes it. It has one
asset, `src`. The asset has no `os`/`arch`, so it serves every platform. Its
encoding is a zstd tarball, so it unpacks as the directory `src/`.
`entries.functions` names a file inside that directory.

```json
{
  "manifest": 1,
  "name": "node",
  "version": "0.3.1",
  "host": { "name": "buildfile.starlark", "requires": 1 },
  "entries": { "functions": "src/functions.star" },
  "assets": {
    "src": [
      { "url": "plugin-node-src.tar.zst", "encoding": "tar+zstd", "checksum": "sha256:e3b0…" }
    ]
  }
}
```

This is a native plugin, also as `pack` publishes it. It has three assets:

- `lib` is the library, with one variant per platform. Every `entries` value
  names it.
- `templates` is one archive for every platform.
- `protoc` is a binary that the plugin's targets run. It has one zip per
  platform, from its upstream release.

```json
{
  "manifest": 1,
  "name": "go",
  "version": "0.42.0",
  "host": { "name": "core.native", "requires": { "protocol": [1, 2] } },
  "entries": { "providers": "lib", "drivers": "lib", "functions": "lib" },
  "assets": {
    "lib": [
      { "os": "darwin", "arch": "arm64", "encoding": "zstd", "checksum": "sha256:41aa…",
        "url": "plugin-go-lib_darwin_arm64.zst" },
      { "os": "linux", "arch": "amd64", "encoding": "zstd", "checksum": "sha256:c07e…",
        "url": "plugin-go-lib_linux_amd64.zst" },
      { "os": "linux", "arch": "arm64", "encoding": "zstd", "checksum": "sha256:5b19…",
        "url": "plugin-go-lib_linux_arm64.zst" }
    ],
    "templates": [
      { "encoding": "tar+zstd", "checksum": "sha256:a7f2…", "url": "plugin-go-templates.tar.zst" }
    ],
    "protoc": [
      { "os": "darwin", "arch": "arm64", "encoding": "zip", "checksum": "sha256:b0a9…",
        "url": "https://github.com/protocolbuffers/protobuf/releases/download/v29.3/protoc-29.3-osx-aarch_64.zip" },
      { "os": "linux", "arch": "amd64", "encoding": "zip", "checksum": "sha256:3e86…",
        "url": "https://github.com/protocolbuffers/protobuf/releases/download/v29.3/protoc-29.3-linux-x86_64.zip" },
      { "os": "linux", "arch": "arm64", "encoding": "zip", "checksum": "sha256:6f12…",
        "url": "https://github.com/protocolbuffers/protobuf/releases/download/v29.3/protoc-29.3-linux-aarch_64.zip" }
    ]
  }
}
```

| Field | Meaning | Rule |
| --- | --- | --- |
| `manifest` | Format version | Must be `1`. heph reads it before anything else. So the error for a manifest of a later format says that, and not what this heph cannot read in it. |
| `name` | The plugin's `heph.<name>` namespace | `[a-z_][a-z0-9_]*`, unique across every plugin. `core`, `plugin` and `heph` are reserved, as is every builtin's name. |
| `version` | The plugin's own version | Shown in messages and `heph tool plugin list`. Never hashed. |
| `description` | What the plugin is, in one line | Optional. `add`, `check` and `list` show at most 200 bytes of it, with control characters escaped. Never hashed. |
| `host` | The plugin's default host, `{ "name", "requires" }`, and optionally `url`: where the manifest of the host's plugin is published | Runs every entry written as a plain path. Required when an entry is a plain path. Refused when no entry uses it, unless heph skips an entry, because that entry may use it. |
| `entries` | Which plugin path serves each component kind, and on which host: `providers`, `drivers`, `functions`, `hooks`, `runners`, `presenters` and `sources` (credentials, see [CREDENTIALS.md](CREDENTIALS.md)), `cache_backends` (remote cache backends), `hosts` (see [Writing a host](#writing-a-host)) | At least one. heph skips a key that it does not know (below). A plain path runs on the default `host`. An object `{ "host": {…}, "path": "…" }` runs on its own host. |
| `assets` | The files the plugin ships: asset name → variants | At most 1,000. See [Assets](#assets). |

A plugin has at most one provider, and needs none. A plugin with only a driver,
or with any other kind alone, is a whole plugin.

heph skips an `entries` key that it does not know, whatever its value. A later
heph may add a kind of component, and the rest of the plugin still works on this
one. A plugin with no kind that this heph knows loads and provides nothing.
`heph tool plugin list`, `check` and `add` name what heph skips. `pack` refuses
such a key, so a misspelled kind is not published.

heph also ignores any other key that it does not know, at every level and
whatever its value. So a misspelled optional key counts as left out. Loading
says nothing about it, and `check` names the ones inside a `host` object. `pack`
names the key by its path, refuses it, and publishes nothing:
`key "assets.src[0].encodng" is not known to this heph, which ignores it at
load; correct or remove it, or use a heph that knows it`. Put what an older heph
must not miss into `requires`, because the host checks that.

heph refuses a manifest if a required key is missing, or if the value of a known
key is wrong. It also refuses a manifest over 1 MiB. If `assets` or `entries` has a
key twice, the last one counts. For a manifest with two errors, heph reports the
first failed check in this order:

1. the format version;
2. the form of each known key;
3. the plugin's name;
4. assets;
5. entries;
6. at load: hosts, kinds, `requires`, and then the platform, encoding and url of
   the selected variant.

### Hosts

`host.name` names a host component, `<plugin>.<local>` like a driver.
`host.requires` is what the plugin needs from that host, in the host's own
format. The host checks it before heph fetches any asset. The host refuses a form
that it does not know, with a hint to upgrade heph, because a later heph may add
a form.

| Host | Owner | `requires` | Kinds it runs |
| --- | --- | --- | --- |
| `core.native` | The engine | An object, `{"protocol": [1, 2], "needs": ["runtime_read"]}`: see [below](#what-a-library-requires) | Every kind |
| `buildfile.starlark` | The builtin `buildfile` plugin | An integer API level, today `1`. A level-N host runs every plugin of level N or lower unchanged | `functions` |
| `<plugin>.<local>` | Another plugin in `plugins:` | Its own format: see its docs. `heph tool plugin check <plugin>` gives a summary | The kinds it declares. `check` lists them |

Every entry that a plugin runs on `core.native` names the same file, because one
library is one plugin. The plugin's other assets are data. The library reaches
them as `//@heph/plugin` targets or through `ctx.asset` (see
[Files a plugin ships](#files-a-plugin-ships)).

### A plugin on another plugin's host

Say the plugin `text` provides the host `text.lines`, and `greet` runs on it.
To use `greet`, install both, in any order:

```yaml
plugins:
  - builtin: buildfile
  - url: https://h/plugin-greet.json
    checksum: sha256:41d7…
  - url: https://h/plugin-text.json
    checksum: sha256:9be0…
```

After that, `greet` is a plugin like any other. A BUILD file calls
`heph.greet.hello()`, and the options of `greet` are on its own entry.

- **Without `text`, `greet` doesn't load.** The error says which plugin to add.
  If `greet`'s manifest has a `host.url`, the error also says where to get that
  plugin. heph never fetches that address itself.
- **You trust `text` with all that `greet` gets:** its options, its files and its
  credentials, secrets included. `heph tool plugin add` names every plugin that
  the new one runs on.
- **An error starts with the plugin it is about:** `plugin "greet" 0.3.0 (on host
  "text.lines" of plugin "text" 1.0.0): …` is about `greet`. `plugin "text" 1.0.0
  (…) is not a usable heph plugin: its host "lines" did not say whether it can
  run the plugin "greet": …` is about `text`.

`greet`'s manifest:

```json
{
  "manifest": 1,
  "name": "greet",
  "version": "0.3.0",
  "description": "Greetings for BUILD files",
  "host": { "name": "text.lines", "requires": 1, "url": "https://h/plugin-text.json" },
  "entries": { "functions": "words" },
  "assets": { "words": [ { "checksum": "sha256:c21b…", "url": "greet-words.txt" } ] }
}
```

### What a library requires

On `core.native`, `requires` repeats what the library reports about itself when
heph connects to it:

- `protocol`: the lowest and the highest protocol number that the library speaks.
- `needs`: the heph features that the library cannot work without. Leave it out
  if there are none.

heph refuses a plugin that it cannot satisfy before it downloads any of the
plugin's assets. The message names the side to upgrade. heph continues with the
other entries and then fails once. That error lists every plugin that heph could
not load, in the order of `plugins:`. Three cases are about the host:

- If the host's own plugin is not loaded, the message names the host
  (`host_refused`).
- If no plugin has the host, the message says which plugin to add.
- If plugins run on each other's hosts, the message names them and the circle
  they form.

After the download, what the library reports decides. If the manifest says
something else, heph refuses the plugin and says what differs. Repack the plugin
in that case.

heph skips a key inside this object that it does not know, as it does in
`entries`. So a later heph can add a key, and an earlier heph still loads the
plugin. The two keys above never change.

A version string in `requires`, like `"0.28.0"`, is older than heph's plugin
protocol. See
[Migrating from the old manifest](#migrating-from-the-old-manifest).

### One plugin on several hosts

An entry can name its own host, so one plugin can ship a native driver and the
Starlark functions that declare targets on it:

```json
{
  "manifest": 1,
  "name": "proto",
  "version": "1.2.0",
  "host": { "name": "core.native", "requires": { "protocol": [1, 2] } },
  "entries": {
    "drivers": "lib",
    "functions": { "host": { "name": "buildfile.starlark", "requires": 1 }, "path": "star/functions.star" }
  },
  "assets": {
    "lib": [
      { "os": "darwin", "arch": "arm64", "encoding": "zstd", "checksum": "sha256:9d4c…", "url": "plugin-proto-lib_darwin_arm64.zst" },
      { "os": "linux", "arch": "amd64", "encoding": "zstd", "checksum": "sha256:1f6a…", "url": "plugin-proto-lib_linux_amd64.zst" },
      { "os": "linux", "arch": "arm64", "encoding": "zstd", "checksum": "sha256:e85b…", "url": "plugin-proto-lib_linux_arm64.zst" }
    ],
    "star": [ { "encoding": "tar+zstd", "checksum": "sha256:3ac7…", "url": "plugin-proto-star.tar.zst" } ]
  }
}
```

`star/functions.star` names the plugin's own driver like any other:

```python
def library(name: str, srcs: heph.types.Deps) -> str:
    """Generated code for srcs, built by this plugin's own driver."""
    return target(name = name, driver = "proto.compile", deps = srcs)
```

The rules:

- **One plugin.** Every host gets the same name, version, `options` and
  asset tree. The plugin is one `heph.<name>` namespace. heph registers all of it
  or nothing.
- **One spelling per entry.** heph refuses an entry object whose host is the
  default host. Write that entry as the plain path. heph also refuses a default
  `host` that no entry uses.
- **One `requires` per host.** Entries on the same host state the same
  `requires`. heph compares them as JSON values (`1` and `1.0` differ).
- **One host per kind.** A kind comes from one entry, so a plugin cannot have
  both native and Starlark functions.
- **Exactly the kinds listed.** The host of an entry must run the entry's kind,
  and heph checks this before any download. Each host must return the kinds of
  its own entries, no fewer and no more.
- **The first failure stops the plugin.** Hosts run once per plugin, in bytewise
  name order (`buildfile.starlark` before `core.native`). So a broken Starlark
  module fails before any `dlopen`.

Each host has its own format for `requires`, so one manifest can hold both
`{ "protocol": [1, 2] }` and `1`.

## Assets

`assets` maps each asset's name to its variants. The name is the asset's place
in the plugin's namespace. A file encoding gives the file `<name>`, and an
archive encoding gives the directory `<name>/`. Two assets never share a path.

| Field | Meaning | Rule |
| --- | --- | --- |
| name (the key) | The asset's name and place | `[a-z0-9][a-z0-9._-]*`, at most 64 bytes |
| `url` / `local` | Where the variant comes from | Exactly one. A `url` is absolute, or relative to the manifest (see [Relative urls](#relative-urls)). `local` is a path relative to the manifest's directory, without any `..`. heph uses that file in place |
| `checksum` | `sha256:` + 64 lowercase hex, of the bytes as fetched | Required on `url`, for every host, `core.native` included. heph checks it before any decoding. Refused on `local` |
| `os`, `arch` | The platform the variant is for, in Go's spelling: `darwin`/`linux`, `amd64`/`arm64` | Both or neither |
| `encoding` | How the fetched bytes become files | `identity` (default), `zstd`, `gzip`: one file. `tar`, `tar+zstd`, `tar+gzip`, `zip`: a directory. heph never guesses it from the bytes. Refused on `local` |
| `executable` | A file encoding's file is `0555`, not `0444` | Default `false`. Refused on an archive encoding and on `local`, whose mode is the file's own |

- **Variants.** An asset has one of two forms, and heph refuses a mix of them:
  - exactly one variant with no `os`/`arch`, which serves every platform;
  - at most one variant per platform.

  All variants of an asset are the same kind: all file encodings or all archive
  encodings. So a path into the asset is valid on every platform or on none.
- **Selection.** Each asset takes the variant of this platform, or its one
  variant without a platform. heph skips a variant for a platform that it does
  not know (`freebsd`), so a later platform breaks no older heph.
- **`local` is for development.** heph refuses a `local` asset in a manifest
  fetched by `url:`. A manifest with `local` assets can also have `url` assets,
  for the files of another project. Those urls are absolute, because a manifest
  names a file beside it with `local`.
- **Start-up assets** are the ones that `entries` names. Each must have a variant
  for this platform, and heph checks this before it downloads anything
  (`plugin "go" 0.42.0 (manifest …) has no asset lib for
  linux/arm64`). heph fetches them at load, in parallel.
- **Lazy assets** are all the others. heph fetches one when it stages a target
  that depends on it, or when the plugin calls `ctx.asset`. A lazy asset with no
  variant for this platform fails at use
  (`plugin "go" has no asset protoc for linux/arm64`), and the plugin still
  loads.
- **Unknown values.** heph refuses an `encoding` or url scheme that it does not
  know, before any download, with "upgrade heph". It checks only the variant that
  this platform selects, and not the variants of other platforms.
- **Archives are hostile input.** They unpack through `crates/archive` with
  every rule in [ARCHIVE.md](ARCHIVE.md), plus these tree rules:
  - No symlinks, hardlinks, devices or fifos.
  - Names are UTF-8. A component has at most 255 bytes, and a path at most 1,024.
  - No two paths are equal after NFC normalization or case folding. This holds on
    every platform, so a plugin published from Linux does not break on macOS.
  - An asset has at most 10,000 entries and 2 GiB. heph counts both while it
    downloads and decodes.

### Plugin paths

A **plugin path** names a file in a plugin's namespace. It is `<asset>` for a
file asset, or `<asset>/<relpath>` for a file inside an archive asset. The part
before the first `/` is the asset name. Each relpath segment is non-empty, is not
`.` or `..`, and holds no `\`, NUL or control character.

`entries`, `load()`, `heph.plugin.file`, the SDK's `plugin_file` and the
`//@heph/plugin` address all take this one form. heph matches it byte for byte
against the recorded file list of the asset, never against the filesystem.

heph refuses an archive asset without a relpath, a relpath on a file asset, and
an unknown asset. The error names the place where the path is written:

```
plugin "x" (manifest <src>): entries.functions names src, an archive asset; name a file inside it, src/<relpath>
plugin "x" (manifest <src>): entries.functions names lib/x, but lib is a file asset; name it lib
plugin "x" (manifest <src>): entries.functions names asset "srcs", which the manifest does not list
```

## Relative urls

A `url` with a scheme is absolute: `https` or `http`. `check` warns on `http`.
`pack` refuses it in the development manifest, and warns if `--base-url` has it.

A `url` without a scheme is **relative to the manifest**.
`plugin-node-src.tar.zst` is the file beside it, and `../v0.3.0/x` reaches
another directory. So you can mirror a release directory unchanged. The move
changes only the `url:` in `.hephconfig`, never its checksum.

- **Resolution** follows the rules for a link in a web page (the
  [URL standard](https://url.spec.whatwg.org/)). It accepts `x`, `../x`, `/x` on
  the same host, `//host/x` with the same scheme, `%20`, and a query of its own.
  A `..` above the root stays at the root.
- **Refused:** an empty url, and a `:` or `@` before the first `/`. The reason is
  that `user:password@host/x` is an absolute url without its scheme. Write
  `./@scope/x` for a directory named `@scope`.
- **The base of a `url:` manifest** is the `url:` as written in `.hephconfig`,
  **never a redirect target**. GitHub redirects every release download to a
  signed storage url that expires. heph does not pass on the query of the base,
  and passes its userinfo only to its own host.
- **The base of a `path:` manifest** is its path as `.hephconfig` resolves it:
  `~/` is expanded, and a relative path is joined to the workspace root.
- **In a `path:` manifest** a relative url names a file beside the manifest.
  heph reads the file, checks its checksum, and stores it like a download. heph
  copies the file once and never uses it in place. The checksum is the store key,
  so heph does not see a later edit to that file. To edit files live, use `local`.
- **Hashes.** No url, as written or resolved, reaches a hash, a store key, a
  store path or an output.
- **Messages** show a url as resolved, `asset src (https://…/plugin-node-src.tar.zst)`.
  A url in a message or in `--json` has no userinfo, query or fragment. heph does
  not show a url that it refuses.

## Installing a plugin

```yaml
plugins:
  - builtin: buildfile        # provides the buildfile.starlark host
  - url: https://github.com/acme/heph-node/releases/download/v0.3.1/plugin-node.json
    checksum: sha256:0c4f…
    options: { package_manager: npm }
  # while developing the node plugin, instead of the url: entry above:
  # - path: ../heph-node/plugin.json
```

| Key | Meaning |
| --- | --- |
| `url:` | A published manifest. Needs `checksum:`, the sha256 of the manifest's bytes: `plugins entry <url> has no checksum; run heph tool plugin add <url>, or copy the checksum from the release's .sha256 file, or remove the entry`. The checksum fixes the manifest, and so it also fixes every asset's checksum, the hosts and the entries. |
| `checksum:` | `sha256:<hex>`. Only on a `url:` entry. |
| `path:` | A manifest on disk, read on every run. `~/` is expanded, and a relative path is joined to the workspace root, not the cwd. Only a manifest from a `path:` entry may have `local` assets. |
| `options:` | The plugin's options. Every host that the plugin uses gets them. |
| `remote_cache_writes: true` | Only on a `path:` entry. See below. |

heph refuses a `host:` key, because the manifest names the host of each entry.

Plugins register in this order, whatever their hosts:

1. always-on builtins;
2. `builtin:` entries;
3. `path:`/`url:` entries, in the order of `.hephconfig`.

heph asks the plugins in the same order. The order does not have to follow the
hosts. A plugin may come before the plugin whose host it runs on, and heph loads
it after that one.

**Nobody writes a checksum by hand.** `heph tool plugin add <manifest-url>`
writes the `url:` entry with its checksum. `pack` writes the checksum beside the
manifest that it publishes, as `plugin-<plugin>.json.sha256`. The file holds
`sha256:<hex>`, the `.hephconfig` spelling.

### Which source do I use

| You are | `.hephconfig` | The manifest's assets | Checked |
| --- | --- | --- | --- |
| Writing the plugin | `path:` to your checkout's manifest | `local`, e.g. `{ "local": "." }` | Nothing. heph uses the files in place, and the next run sees your edits |
| Trying a release before publishing it | `path:` to `pack`'s output manifest | relative `url`s, beside it | Each asset's checksum. heph copies the asset into the store once |
| Using a published plugin | `url:` + `checksum:` | relative or absolute `url`s | The manifest's checksum, then each asset's |

Develop with `local`, run `pack`, and try the packed directory through `path:`.
Then publish it, and install it by `url:`.

### Remote-cache writes and `local` plugins

A `local` asset is in no cache key. So if a plugin provides **drivers or
runners** and has a `local` asset, heph refuses remote-cache **writes** for the
run. heph still reads the remote cache. It says why once:

```
remote cache writes are off: plugin "proto" provides drivers or runners and has a local asset, which no cache key covers; set remote_cache_writes: true on its plugins entry to keep them
```

Every `local` asset that this platform selects counts, not only one that an entry
names. A released library may read the `local` file beside it, and heph does not
know whether it does.

Without this rule, heph would write the outputs of a development driver to the
remote cache under the keys of the released driver. A plugin that provides no
drivers and no runners, such as one with functions only, does not turn writes
off. heph hashes its functions as the targets that they declare.

`remote_cache_writes: true` turns the writes on again. It is per plugin, so trust
in one local plugin does not open the cache to another:

```yaml
plugins:
  - path: ../heph-proto/plugin.json
    remote_cache_writes: true
```

The same rule holds for a plugin whose drivers or runners run on the host of a
plugin with a `local` asset. What that host does is in no key either. The warning
then names the host's plugin, and `remote_cache_writes` goes on the entry
of that plugin. What you built with a `local` host stays in the local cache after
you go back to its release.

## The plugin store

heph keeps every asset that it fetches by url, and every `url:` manifest, in the
plugin store:

```
~/.heph/plugins/store/v1/
  sha256-<key>/          # the asset's files, read-only (files 0444 or 0555, dirs 0555)
  sha256-<key>.files     # each file's relpath, sha256 and exec bit, sorted by bytes
  sha256-<key>.ready     # written last: the entry is complete and verified
  sha256-<key>.lock      # held shared while an engine uses the entry
```

- **The key comes from the content.** It is a sha256 over the variant's
  `encoding`, `executable`, `checksum`, and the unpack version of each decoder
  that the encoding uses. The url, the asset name and the plugin name are not in
  it. So heph stores the same bytes once, across plugins and platforms, and a
  re-published url can never serve a stale asset. The key of a `url:` manifest is
  its `.hephconfig` checksum.
- **heph verifies an entry once.** It builds the entry under an exclusive lock,
  in this order:
  1. download;
  2. check the checksum, before any decoding;
  3. decode with the tree rules;
  4. record the digest of each file;
  5. write `.ready`.

  Once `.ready` exists, heph trusts the bytes, as it trusts `<home>/cache`, and
  never hashes them again at use. At most 8 downloads run at once.
- **heph retries a download** that fails before its first byte, if the failure
  can be temporary (a 5xx or 429, no connection, a timeout). It tries again after
  1s, 2s and 4s, both at start-up and on demand (`hplugin_store::download`).
- **The download of a lazy asset has build events**
  (`crates/core/src/events.rs`):
  - `PluginAssetDownloadStart`, `…Progress` (at most 4 a second), `…Retry` and
    `…End` all carry the download's `id`.
  - `PluginAssetWaitStart` / `…End` exist for each target that waits for the
    download.
  - No event holds a url. An asset that is already in the store has no events.
  - The session records the events. Hooks do not get them.
  - A download that a plugin asked for through `ctx.asset` names no waiting
    target. Every request that runs at that time gets its events.
  - The TUI shows a download on each target that waits for it, or on the status
    line if none does. The CI output has a line when the download starts and when
    heph retries it. The in-flight report counts it.
- **An engine holds the assets that it uses.** It holds each start-up asset for
  the plugin's life, and each lazy asset from its first fetch until the engine
  ends. So no clean removes an asset that a running heph or LSP uses.
- **A run can work offline.** Once the manifest and the assets of a run are in the
  store, the run makes no network call. heph never fetches a lazy asset that
  nothing uses.
- **`local` assets** are not in the store. heph reads them in place. Where heph
  needs a digest of a `local` file (`heph tool plugin list`), it caches the digest
  under `~/.heph/plugins/local-digests/`. The cache checks the file's device,
  inode, size, mtime and ctime. That digest reaches no hash.

**Cleaning is manual.** The store grows across runs until you run `heph tool gc`.
That command removes:

- the stored assets that no plugin of this workspace resolves to and that nothing
  used for 30 days;
- the digests of `local` files that no longer exist;
- the per-platform plugin cache of older versions,
  `~/.heph/plugins/<os>-<arch>/`, which the store replaces.

It skips an asset that another process holds, and names the asset and its holder.
A use updates the last-use time of an entry only when that time is over a day old,
so a warm run writes nothing.

`heph tool resolve-plugins --force` fetches again every asset that this workspace
resolves, and nothing else.

heph does not read `HEPH_VERIFY_PLUGINS`, because it verifies an asset when it
stores it.

## Files a plugin ships

A plugin reaches its files in two ways, both by plugin path.

### As a target: `heph.plugin.file` and `//@heph/plugin`

Every plugin path is a target in the synthetic package `//@heph/plugin/<plugin>`,
in the `@heph/fs:file` form:

```
//@heph/plugin/node:file@path=src/scripts/build.sh
//@heph/plugin/node:file@path="src/scripts/my build.sh"
```

The path is an argument, never the target name. It has quotes when it needs them,
and both spellings parse to the same address. Plugin code gets the address from
`heph.plugin.file(path)` (Starlark) or the SDK's `plugin_file(path)` (native). It
passes the address as a `dep` or a `tool`:

```python
target(name = name, driver = "bash", deps = srcs,
       tools = [heph.plugin.file("src/scripts/build.sh")],
       run = "build.sh", out = "dist")
```

- **The path is relative to the sandbox.** heph stages the file there like any
  dep, so no store path reaches an argv, an env or an output. A file that a
  subprocess needs always goes this way.
- **The key needs no download.** The hashout of a `url` asset target covers where
  the file lands (plugin, asset, relpath) and the asset's store key. That store
  key comes from the manifest, never from the url or the downloaded bytes. So heph
  computes a consumer's key without a download, and a downstream cache hit
  downloads nothing. heph fetches the bytes only when it stages a consumer.
- **The key of a file inside an archive covers the whole archive.** Every release
  of `src` moves the key of every consumer of every `src/…` file, unchanged files
  included. If targets use a file often, ship it as its own file asset. Its key
  then stays the same across releases as long as its bytes do.
- **heph checks what it stages.** The bytes come from the store entry that the
  hashout names. A checksum mismatch fails the consumer, with no fallback. The
  relpath must be in the entry's file list, byte for byte, and name a regular
  file. A failed lazy fetch fails the consumer, the plugin stays loaded, and the
  next run tries again.
- **A `local` asset target** works like `@heph/fs:file`. heph never caches it, and
  hashes its content and exec bit again each time it reads the file. So the keys
  of its consumers follow edits.
- **The heph cache never holds the asset target itself**, because the store holds
  it.
- **Queries do not list it.** `heph query //...` never enumerates `@heph/plugin`
  packages, because heph would have to download an archive to list its files. An
  address resolves on its own.
- **Errors.** The `heph.plugin.file` call refuses an unknown asset, an archive
  asset without a relpath, a relpath on a file asset, and a malformed path. A
  missing file inside an archive fails when heph stages the consumer.

`heph.plugin` exists only inside a plugin module. In a BUILD file it gives the
error `heph.plugin is only defined inside a plugin module`.

### In process: `ctx.asset` (native plugins)

A native plugin can read an asset in its own process through the SDK. For example,
a provider does it to list packages, and a driver does it at parse:

```rust
let tree = ctx.asset("templates").await?;   // fetched if lazy, at most once per engine
let text = tree.read("go/main.go.tmpl")?;  // checked against the recorded digest
let key = tree.digest_of("go")?;           // one digest over every file under go/
```

`ctx` is the `assets` of the `CreateCx` that `build` gets. A component can keep
it. `ctx.asset` returns a `PluginTree`:

| Method | Does |
| --- | --- |
| `open(relpath)` / `read(relpath)` | Streams or reads the file, and checks its bytes against the recorded digest. A mismatch fails the read |
| `digest(relpath)` | Gives `(relpath, sha256, executable)` |
| `digest_of(prefix)` | Gives one digest over every file under a prefix, the set of paths included. It is for a component that lists a directory |
| `files()`, `is_file()`, `name()` | Give the file list (sorted by bytes), whether the asset is a file asset, and its name |
| `root()` | Gives the absolute path, **unverified**. The plugin is responsible for reads through it |

A file asset is a one-file tree whose relpath is the asset name. For a stored
asset the digests come from the store's file list. For a `local` asset the SDK
computes each digest on first request and keeps it for the process. So an edit
between parse and run fails the read, and does not build under the old key.

Concurrent callers of `ctx.asset` share one download. The SDK does not keep a
failed download, and it returns a start-up asset without a fetch. If you drop the
future, you cancel the call (`asset_cancellable(name, token)` stops on a token). A
shared download continues while another caller waits for it.

The engine cannot check the following rules, so the plugin must follow them. The
docs of the SDK's `files` module say the same:

- Pass a file that a target's subprocess needs as a dep or a tool, by its
  `plugin_file` address. Never pass it as a path from a `PluginTree`.
- If an asset that you read in process affects what a target produces, put it in
  that target's def hash. Use the digests of the files that you read, or the
  `digest_of` of a directory that you list.
- Run a binary from an asset through `crates/execrunner`. Its store path must
  reach no hash, no hashed argv and no output.
- No absolute path from `root()` may reach a hash or an output.

`plugin_file(path)` builds the address from the plugin's name, which the SDK
records at create. An in-process (builtin) plugin uses
`plugin_file_in(plugin, path)`. Both check only the path grammar.

## Authoring a native plugin

A native plugin is a Rust library that depends on `plugin-sdk` and on no other
crate of heph's. The SDK has the traits, everything that their signatures name,
and the crates that an author needs beside them (`anyhow`, `async_trait`,
`serde_json`, `BoxFuture`).

### From an empty directory to a built target

You need [heph](../README.md#install), a stable Rust,
[devenv](https://devenv.sh), and a C compiler (on macOS the Command Line Tools).

**1. Get the SDK.** It isn't on crates.io, and a part of it is generated code
that is not in git. So a `git = "…"` dependency doesn't build. The SDK must be a
path into a checkout of heph in which `gen` has run.

```sh
git clone https://github.com/hephbuild/heph
(cd heph && devenv shell -- gen)     # again after each `git pull`
```

**2. Make the crate**, beside the checkout and outside it, from a copy of the
smallest plugin. It has a driver, a provider and a function:

```sh
mkdir -p hello/example/app && cd hello
cp -R ../heph/crates/plugin-example/src .
```

Write this `Cargo.toml`. The crate's own only works inside heph's workspace:

```toml
[package]
name = "hello"
version = "0.1.0"
edition = "2024"

[lib]
crate-type = ["cdylib"]

[dependencies]
plugin-sdk = { path = "../heph/crates/plugin-sdk" }
tracing = "0.1"
```

```sh
cargo build     # in your own shell, not in heph's devenv shell
```

This writes `target/debug/libhello.dylib` on macOS and `target/debug/libhello.so`
on Linux.

**3. Write the development manifest**, `plugin.json`. It uses the library where
cargo writes it. A variant for another platform may name a file that you don't
have:

```json
{
  "manifest": 1,
  "name": "hello",
  "version": "0.1.0",
  "host": { "name": "core.native", "requires": { "protocol": [1, 2] } },
  "entries": { "providers": "lib", "drivers": "lib", "functions": "lib" },
  "assets": {
    "lib": [
      { "os": "darwin", "arch": "arm64", "local": "target/debug/libhello.dylib" },
      { "os": "linux", "arch": "amd64", "local": "target/debug/libhello.so" },
      { "os": "linux", "arch": "arm64", "local": "target/debug/libhello.so" }
    ]
  }
}
```

`requires` and the keys of `entries` must match what the library reports about
itself. `heph tool probe-native target/debug/libhello.dylib` prints both:
`{"requires":{"protocol":[1,2]},"kinds":["providers","drivers","functions"]}`.
The command loads the library. If the plugin cannot be created without some
option, add `--options '{"name": "value"}'`. The command refuses a library that is
older than the protocol, and `HEPH_PROTOCOL_*` does not change what it prints.

```console
$ heph tool plugin check .
plugin hello 0.1.0 (/home/me/hello/plugin.json)
  code  target/debug/libhello.dylib  darwin/arm64 (this machine)  local (live)  also linux/amd64, linux/arm64
  runs on  core.native  requires {"protocol":[1,2]}
  status  ok, protocol 2
loads
```

**4. Use it in a workspace.** `example/.hephconfig`:

```yaml
plugins:
  - builtin: buildfile
  - path: ../plugin.json
```

`example/app/BUILD`:

```python
target(
    name = "hi",
    driver = "hello.greet",
    doc = heph.hello.greeting(),
)
```

```console
$ cd example
$ heph run //app:hi --cat-out
hello
```

`heph run //example:hello --cat-out` prints the same, from the target that the
plugin's provider declares.

**5. Change it.** Set `GREETING` in `src/lib.rs` to `"good morning\n"` and run
`cargo build` in `hello`. Then run `heph run //app:hi --cat-out` in `example`
again. It prints `good morning`. Each run of heph loads the library again, so you
do not install or restart anything.

This driver's targets run each time, because heph does not cache a `TargetDef` by
default. To cache it, set `def.cache = CacheConfig::on(true)` (of
`plugin_sdk::driver::targetdef`). After that, a target runs again only when its
key moves, and your code is in no key. So put all that the output depends on in
`def.hash`. That includes:

- the plugin's `options:`;
- a version that you raise when the code writes something else.

`heph run --force` runs the target even if its key did not move. Use it while you
try things out.

To publish the plugin, point the manifest at release builds and run
`heph tool plugin pack .` (see [`pack`](#pack)). It needs the library of every
variant that the manifest names. So collect them first, or leave a platform out.

### When it goes wrong

**An error** that `run` returns fails the target, and heph exits 1. heph shows the
text of the error as you wrote it, so put no secret in it:

```
✗ //app:hi
  no greeting
```

**A panic** in a method that heph calls also fails the target. heph and its other
targets continue:

```
✗ //app:hi
  plugin `hello` panicked in driver `hello.greet` during run(//app:hi): lost it (HEPH_LOG=info,plugin_sdk::seam_panic=debug logs where it panicked)
```

With that `HEPH_LOG`, a line above it has `location=src/lib.rs:89:9`. No setting
prints a backtrace, so use a debugger for that. Don't build with
`panic = "abort"`, because a panic then ends heph.

**Logs.** Use `tracing`. The lines go to heph's own log, on stderr:
`tracing::info!("wrote it")` prints ` INFO wrote it plugin=hello`. heph shows
`info` and above. `HEPH_LOG=info,hello=debug` adds your `debug!` lines. The name
in both is the crate's (with `_` for `-`), not the plugin's. Don't use `println!`.
It writes into heph's stdout, where `--cat-out` and `--json` write too.

**A debugger.** The library runs inside heph's process. So start heph under the
debugger, in the workspace (`example`). A breakpoint in a library that isn't
loaded yet is `pending` until heph loads the library. Name the file with your
crate's directory, because many crates have a `src/lib.rs`:

```console
$ rust-lldb -- heph run --no-tui --force //app:hi
(lldb) breakpoint set --file hello/src/lib.rs --line 87
(lldb) run
Process 72971 stopped
* thread #42, name = 'heph-plugin-worker', stop reason = breakpoint 1.1
```

**Tests.** Test your own functions with `cargo test`, as in any crate. To test the
whole plugin, use `heph tool plugin check .` and `heph run` in a small workspace
such as `example`. They load the library as your users' heph does.

heph's crate `plugin-testkit` is only for the plugins in heph's own tree. It makes
heph's types exhaustive. So code can compile with it that
[a later heph breaks](#what-can-change-in-a-later-heph-without-breaking-your-plugin).

### What is in the library

This is `src/lib.rs` of `crates/plugin-example` without its imports and
its provider, `Hello`:

```rust
plugin_sdk::export!(PluginDef::new(build));

pub fn build(cx: CreateCx) -> anyhow::Result<Plugin> {
    let driver = format!("{}.greet", cx.name);
    Ok(Plugin::new()
        .driver(Arc::new(Greet))
        .provider(Arc::new(Hello { driver }))
        .function(PluginFnDef::new(
            "greeting",
            FnSignature::returning(ParamType::String),
            Arc::new(Greeting),
        )))
}

const GREETING: &str = "hello\n";

struct Greeting;

#[async_trait]
impl PluginFn for Greeting {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        Ok(Value::String(GREETING.to_owned()).into())
    }
}

/// Writes the greeting to the file `greeting` of the target's package.
struct Greet;

#[async_trait]
impl ManagedDriver for Greet {
    fn config(&self, _: ConfigRequest) -> anyhow::Result<ConfigResponse> {
        Ok(ConfigResponse::new("greet"))
    }

    fn schema(&self) -> DriverSchema {
        DriverSchema::default()
    }

    async fn parse(
        &self,
        request: ParseRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ParseResponse> {
        let addr = request.target_spec.addr.clone();
        let file = Path::new(Content::FilePath(format!("{}/greeting", addr.package)));
        let mut def = TargetDef::new(addr);
        // The output group with no name.
        def.outputs = vec![Output::new("", vec![file])];
        def.hash = GREETING.into();
        // What the target's `resources` declares. It is in no hash.
        def.resources = Resources::from_config(&request.target_spec.config)?;
        Ok(ParseResponse::new(def))
    }

    async fn apply_transitive(
        &self,
        request: ApplyTransitiveRequest,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ApplyTransitiveResponse> {
        Ok(ApplyTransitiveResponse::new(request.target_def))
    }

    async fn run<'a, 'io>(
        &self,
        request: ManagedRunRequest<'a, 'io>,
        _: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        std::fs::create_dir_all(&request.sandbox_pkg_dir)?;
        std::fs::write(request.sandbox_pkg_dir.join("greeting"), GREETING)?;
        Ok(ManagedRunResponse::default())
    }
}
```

`Plugin::driver(driver)` and `Plugin::provider(provider)` add a component under
the name that its own `config` returns. That is the only place that names it. A
BUILD file writes `<plugin>.greet` for the name `greet`. An empty name gives
`<plugin>` itself, which is what a provider usually has. If a `config` fails, heph
refuses the plugin.

#### Commands and the CAs of the machine

Some networks intercept TLS with a CA that an admin adds to each machine. A command
that your driver starts doesn't know that CA, so its downloads fail there. heph gives
each run one PEM file with every CA to trust, the public ones too. Pass it on with one
line, before you set the variables of the target:

```rust
command.envs(request.request.ca_bundle.as_ref().map(|file| ("SSL_CERT_FILE", file)));
command.envs(&target_env);
```

- Many tools read `SSL_CERT_FILE`. For another tool, use the variable or the option
  that it has for a CA file.
- A value that the target sets wins. That is why `target_env` comes second.
- `None` means that there is nothing to add. Then set nothing.
- The path and the CAs differ between machines. Never put them into an output, a key
  or an environment that your plugin captures and keeps.

A plugin gets the file if it is built with a `plugin_sdk` that has this field. For an
older plugin, `heph inspect network <addr>` says `plugin_cannot_receive`. What is in the
file: [EXEC_RUNNERS.md](EXEC_RUNNERS.md#the-cas-added-to-this-machine).

#### Checking a connection of your driver

With `heph inspect network <addr> --check <host>`, a user checks a connection from where
a target runs. heph then calls `ManagedDriver::check_network`. What you do depends on
where your driver connects:

- **Your driver starts a command.** heph gives you a helper program in `req.helper`.
  Start it in place of the target's command, in the same runner and with the same
  environment. Use the functions that `run` uses, so that a check and a run cannot
  differ.
- **Your driver connects from heph's own process.** Write nothing. The default answer is
  `NetworkCheck::FromHeph`, and heph makes the connection itself.
- **Your driver starts a command, and cannot start the helper.** Return
  `NetworkCheck::refused` with the reason. heph cannot see that your driver starts a
  command, so the default answer would give a wrong report.

```rust
async fn check_network(
    &self,
    req: NetworkCheckRequest<'_>,
    ctoken: &(dyn Cancellable + Send + Sync),
) -> anyhow::Result<NetworkCheck> {
    let (env, unset) = self.env(req.target, req.ca_bundle.as_deref())?;
    let runner = self.runner(req.run_id, req.target);
    Ok(run_helper(runner, req.helper, req.sandbox_dir, env, unset, ctoken).await)
}
```

`plugin_sdk::network::run_helper` starts the helper and makes the answer. `unset` has the
names of the variables that only a run can set, because their values need a build.
`req.ca_bundle` is the file that a run gets in `ca_bundle`. `req.base_env` can hold
secrets, so do not log it.

If your plugin was built before protocol number 7, heph refuses the check and says so.

#### The machine of your exec runner

The commands of a target in your exec runner get these CAs only if the runner says
that they run on this machine. Implement `ExecRunner::network`, and return one of
these:

- `Network::this_machine(cas)`: the machine that heph runs on. This is also right for a
  container whose connections go out through it. `cas` has the CA certificates that the
  environment has of its own, as PEM, at most 8 MiB. It can be empty. heph adds them for
  the targets of this environment only.
- `Network::OtherMachine`: another machine. Its targets get no CAs from heph.
- `Network::unknown(reason)`: you cannot tell. This is also the answer of a runner
  without the method. Its targets get no CAs from heph, and heph warns with your reason.

```rust
async fn start(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<()> {
    self.container(ctx).await.map(drop)
}

async fn network(&self, ctx: &RunnerCtx<'_>) -> anyhow::Result<Network> {
    let container = self.container(ctx).await?;
    Ok(Network::this_machine(container.read_ca_file().await?))
}
```

Say `this_machine` only if the commands can read the files below heph's home at the same
path (`RunnerCtx::visible_dirs`). The CAs are in a file there.

heph asks while a target runs, and only on a machine that has CAs to add.
`heph inspect network <target> --check` asks on every machine. heph asks once for each
runner target and keeps the answer. It waits 5 seconds. After an error or a late
answer, it asks at most once more. Too many bytes, or a text without a certificate,
count as an error. After an error, heph warns, and the targets run without the CAs.
`ctx.ctoken` says when to stop.

If the answer needs the started environment, start it in `ExecRunner::start`. heph
calls that before it needs the answer, for each target and without a time limit. So do
nothing if the environment is there already. If the start fails, the target fails.

heph trusts the answer and does not check it. It is in no cache key, so do not write
any of it into `runner.json`. An older heph never calls `network` or `start`, so
`prepare` must still start the environment itself.

#### Hooks

You can't write a hook yet. `Hook::on_event` takes a `BuildEvent`, and
`plugin_sdk` doesn't export that name. Only a plugin in heph's own tree can use
it. A later SDK can add the name without breaking a plugin.

A plugin's hook gets the events that have a form in
`proto/protocol/event.proto`, and no others. Three kinds that a builtin hook sees
have no form in protocol numbers 1 to 7. This is what a plugin's hook sees in
their place:

| Not sent | What the hook sees |
| --- | --- |
| `RemoteCacheSkipped`: one target's lookup left out a remote cache, because of the credential that the cache needs | The target's `CacheOutcome`, without the reason. If a cache is off for the whole run, one `RemoteCacheDisabled` says so |
| `CredentialRefresh`: heph renewed a credential while a target ran, or failed to | Nothing about the renewal. If the run fails, the hook sees its `TargetEnd`, as for any other failure |
| `InvocationStart`: an entrypoint's program is about to start | Nothing about the start, and no `ExecuteStart` either. The hook sees what heph builds for the program first, as in any build |

### What can change in a later heph without breaking your plugin

A later `plugin_sdk` can add a field to a struct, a variant to an enum, a method
to a trait, and a name. Your code still compiles with it, because the compiler
already makes you follow these rules:

- Make a struct with its constructor, and set the rest with `with_…` or by
  assigning to the field: `TargetDef::new(addr).with_labels(labels)`. A literal
  (`TargetDef { … }`, also with `..Default::default()`) doesn't compile.
- Use a `..` when you destructure a struct.
- Give a `match` on one of heph's enums a `_` arm.
- Treat a variant that has fields like a struct. Make it with its function
  (`CodegenMode::in_place(true)`), and match it with a `..`.

`crates/plugin-example/src/grows.rs` does each of these once.

A new trait method comes with a body, so your `impl` needs no change.

A few types never change, for example `Exit` and `Disposition`. You can match them
in full.

## Writing a host

A native plugin can provide hosts, so that others write plugins in a language or
a format that heph doesn't know. A host is an `Adapter`. heph gives it a guest,
which is a manifest and its files, and the adapter returns the guest's components.
They are the same functions, drivers and providers that a native plugin has.

This is a whole plugin, which provides the host `text.lines`:

```rust
use plugin_sdk::function::{FnArgs, FnCallContext, FnOutcome, PluginFn, PluginFnDef};
use plugin_sdk::host::{Adapter, AdapterInfo, ComponentKind, Components, Guest, RequiresError};
use plugin_sdk::value::{FnSignature, ParamType, Value};
use plugin_sdk::{CreateCx, Plugin, PluginDef, anyhow, async_trait, serde_json};
use std::sync::Arc;

plugin_sdk::export!(PluginDef::new(build));

fn build(_: CreateCx) -> anyhow::Result<Plugin> {
    Ok(Plugin::new().adapter(Arc::new(Lines)))
}

/// A guest is lines of `name = text`. Each becomes a function that returns the text.
struct Lines;

impl Adapter for Lines {
    fn info(&self) -> AdapterInfo {
        AdapterInfo::new("lines", &[ComponentKind::Functions], "level 1")
    }

    fn check_requires(&self, _: &str, requires: &serde_json::Value) -> Result<(), RequiresError> {
        match requires.as_u64() {
            Some(1) => Ok(()),
            Some(level) => {
                let why = format!("requires level {level} of text.lines; this one has 1");
                Err(RequiresError::Unmet(why))
            }
            None => {
                let why = format!("host.requires is a number for text.lines, not {requires}");
                Err(RequiresError::Misshapen(why))
            }
        }
    }

    fn start(&self, guest: Guest) -> anyhow::Result<Components> {
        let path = guest.entry(ComponentKind::Functions)?;
        let mut made = Components::default();
        for line in guest.files.read_text(path)?.lines() {
            let Some((name, text)) = line.split_once(" = ") else {
                anyhow::bail!("{path}: no ` = ` in {line:?}");
            };
            let signature = FnSignature::returning(ParamType::String);
            let says = Arc::new(Says(text.to_owned()));
            made.functions.push(PluginFnDef::new(name, signature, says));
        }
        Ok(made)
    }
}

struct Says(String);

#[async_trait]
impl PluginFn for Says {
    async fn call(&self, _: &FnCallContext<'_>, _: FnArgs) -> anyhow::Result<FnOutcome> {
        Ok(Value::String(self.0.clone()).into())
    }
}
```

Its manifest is that of any native plugin, with `hosts` in `entries`:

```json
{
  "manifest": 1,
  "name": "text",
  "version": "1.0.0",
  "host": { "name": "core.native", "requires": { "protocol": [1, 2] } },
  "entries": { "hosts": "lib" },
  "assets": { "lib": [{ "local": "target/debug/libtext.dylib" }] }
}
```

The host's full name, which guests write, is `<plugin name>.<first argument of
AdapterInfo::new>`: `text.lines`. The third argument says what the host accepts as
`requires`. `heph tool plugin check` prints it after `accepts`.

A guest with the file `hello = Hello, world` gives BUILD files
`heph.greet.hello()`. The manifest of that guest is
[above](#a-plugin-on-another-plugins-host). While you write a host or a guest,
`heph tool plugin check <name>` loads it with its host and says what is wrong.

**`requires` is your format.** heph calls `check_requires` before it downloads the
guest. A new release of the host must still accept each `requires`, and each
guest, that an earlier release accepted.

**You see everything.** The host gets its guests' options, files and
credentials, secrets included. Keep guests apart. No guest may reach the files,
options or secrets of another guest through your host. heph can't detect it if one
does.

**heph puts nothing of a host or of a guest's code into a key.** The output of a
driver may depend on its own code, its options or its host's version. Such a
driver has that in its def hash, as every driver does, and a runner has it in its
`fingerprint`. `asset.tree()?.digest_of("")` hashes a file of the guest. If the
version of a host can change results, the host tells its guests its version.

**One library, many guests:**

- `start` runs once for each guest, each time heph loads the plugins. Several
  calls can run at the same time. `start` may block. A panic or an error in it
  fails only that guest.
- heph shows an error of a guest's function or driver as the guest wrote it, after
  the guest's name and yours. heph adds no advice, so the error must say what to
  do.
- heph waits for nothing when a guest ends. If some work must finish, make it part
  of a call.
- A program ends with a guest if it was started inside `start` or inside a call of
  that guest's component. A program from a thread or task of your own belongs to
  the host, and ends with the host.
- The whole library has one log filter, the one of the host's plugin.
- All versions of a guest share its `state_dir`, and so do all heph processes of
  the workspace. You may keep things there, such as compiled code. Name each one by
  its content, the host's build, the platform and the settings.

`plugin_sdk::relay` is for a host that passes heph's protocol on to guests that
speak it. It is unstable (feature `unstable-relay`), so any release can change it.

## Authoring a Starlark plugin

A Starlark plugin is a module whose public top-level `def`s appear as
`heph.<plugin>.<fn>`. A call runs the def in the evaluator of the calling BUILD
file. So its `target()` calls declare targets in the caller's package, exactly as
the calls of a hand-written macro do. Its traceback goes from the BUILD file into
the plugin.

[`plugins/jq`](../plugins/jq/README.md) is a small plugin to start from. It has
one function, and another project's binary as a `url` asset. Every heph release
publishes it, as `plugin-jq.json`.

The author's checkout:

```
heph-node/
  plugin.json
  src/functions.star
  src/lib/install.star
  src/scripts/build.sh
```

`plugin.json`, the development manifest:

```json
{
  "manifest": 1,
  "name": "node",
  "version": "0.4.0-dev",
  "host": { "name": "buildfile.starlark", "requires": 1 },
  "entries": { "functions": "src/functions.star" },
  "assets": { "src": [ { "local": "src" } ] }
}
```

`src/functions.star`:

```python
load("./lib/install.star", "install")

def app(name: str, srcs: heph.types.Deps = None, test_cmd: str = "npm test") -> str:
    """A node app: install, build and test targets. Returns the build address."""
    srcs = srcs or [glob("src/**/*")]
    deps = install(name)
    build = target(name = name, driver = "bash", deps = [deps] + srcs,
                   tools = [heph.plugin.file("src/scripts/build.sh")],
                   run = "build.sh", out = "dist")
    target(name = name + "_test", driver = "bash", deps = [deps] + srcs,
           run = test_cmd, labels = ["test"])
    return build
```

`src/lib/install.star`:

```python
def install(name: str) -> str:
    return target(name = name + "_install", driver = "bash",
                  deps = [file("package.json"), file("package-lock.json")],
                  run = "npm ci", out = "node_modules")
```

A user's `web/BUILD`:

```python
heph.node.app(name = "web")
```

This call declares `//web:web`, `//web:web_install` and `//web:web_test`.

### Exports

- The exports are the **public top-level `def`s of the `entries.functions`
  file**. heph parses the file to find them, and does not evaluate it. So heph
  knows the functions before it evaluates any BUILD file. Completion,
  `heph inspect functions` and the "did you mean" check see them.
- **heph skips a name that starts with an underscore.** Make helpers private
  (`_name`) or move them to another module. heph exports only a plain top-level
  `def`. It does not export an alias (`app = _app`), a name from a `load()`, or a
  `def` under an `if`.
- If two `def`s have the same name, the last one counts, as in any Starlark file.
  If the file assigns a value to the name of a `def` (`app = 3`), a call of that
  name fails.
- **Signature** comes from the annotations. `str`, `int`, `float`, `bool`,
  `None`, `list`, `list[T]`, `dict`, `dict[str, T]` and unions of them map to
  their types. `heph.types.*`, callables and unannotated parameters accept any
  value. Starlark checks the annotations at the call.
- **Doc** is the docstring.
- `heph.core.pkg()`, `glob()` and `file()` inside a def use the **calling**
  package. A def also keeps the matrix cell of its caller, so a plugin def works
  as a `heph.core.matrix` cell.

### Loads

`load()` inside a plugin resolves in the plugin's own namespace. `./` and `../`
are relative to the module, and `//` is the plugin root, not the workspace root.

- A load never leaves the plugin's tree.
- A load reaches only the assets that the plugin's entries on
  `buildfile.starlark` name. heph refuses, at load, a load into a lazy asset or
  into an asset that only an entry on another host names.
- A workspace file reaches a plugin only through `heph.<plugin>.<fn>`, never by
  `load()`.
- Starlark plugins do not see each other.

### What is refused

- **At a plugin's top level**, every call that needs a package fails with
  "call this inside a def". These calls are `target()`, `provider_state()`,
  `glob()`, `file()`, any `heph.core.*` and any plugin function. They also fail
  when one of the plugin's own defs makes the call at the top level. Pure builtins
  (`len`, `dict`, …), `heph.plugin.file` and a def that only computes a value are
  allowed. So a frozen plugin module depends only on its files.
- **`heph.core.num_cpu` and `heph.core.resource`** do not exist in a plugin, not
  even inside a def. They return numbers of the host. A plugin function that wrote
  one into a command would give every machine different keys.
- **No file reads.** A plugin has no API to read files. It declares targets that
  read files.
- **A call from another plugin** (through `FunctionCaller`) gives the error
  `heph.node.app: starlark function; callable from BUILD files only`.

### Diagnostics

heph evaluates a plugin's modules once per engine, at the first call of one of
its functions. A run that calls none evaluates none. heph does not keep a failed
evaluation, so the next run tries again. It reports the failure once per run, and
names the plugin's file, never the install path:

```
plugin "node" 0.3.1 failed to evaluate at @node/src/functions.star:12: <error> (this is the plugin, not your BUILD file)
```

Frames inside a plugin print as `@<plugin>/<plugin path>:<line>`. If a plugin def
declares a target, heph reports the user's call as the place of the target.
`heph validate` evaluates every Starlark plugin and reports a broken one once,
under the check `plugin` (`problems[].check` in `--json`).

An evaluation that never ends, such as a plugin def that loops, runs until heph
exits. A BUILD file that loops does the same.

### Editor support

The BUILD-file LSP ([LSP.md](LSP.md#starlark-plugins)) offers completion and hover
for `heph.<plugin>.` from the registry, with each function's signature and
docstring. Go-to-definition on a plugin function opens its `def`. If a document is
one of a loaded plugin's modules, the LSP treats it as a plugin module. Its loads
resolve inside the plugin, and completion offers the plugin's other modules.

Inside a call to `heph.<plugin>.<fn>(…)`, signature help shows the function's
parameters and highlights the one that you type. The text for each parameter comes
from the docstring's `Args:` section ([LSP.md](LSP.md#signature-help)).

When you save an edit to a `local` plugin's files, or to `.hephconfig`, the LSP
rebuilds its engine before its next answer. So the new exports show without a
restart of the server. If the plugin does not load any more, the server keeps the
previous engine and says so ([LSP.md](LSP.md#the-engine)). There is one exception.
On Linux, a native plugin that you rebuild at the same path needs a restart of the
server, because a process there keeps the library that it first loaded from a
path.

The LSP marks a plugin's error in the plugin's own file, on its line, whether the
file is open or not. It marks an error with no place in a file on the plugin's
entry in `.hephconfig`. If a call in a BUILD file fails inside a plugin, the LSP
marks the call, and names the plugin, its file and its line
([LSP.md](LSP.md#a-plugins-errors)).

Current limits:

- The LSP does not recognize a plugin module that the entry's loads never reach.

### The development loop

For a native plugin, see
[From an empty directory to a built target](#from-an-empty-directory-to-a-built-target).

1. Write `plugin.json` with `local` assets and point `.hephconfig` at it with
   `path:`. You package nothing and need no checksum. The next run sees your
   edits.
2. Try it from an `example/` workspace with `heph query`, `heph validate` and
   `heph inspect functions`.
3. Run `heph tool plugin check .`. It checks the manifest as `pack` would and
   evaluates every module.
4. Run `heph tool plugin pack .`. It writes the release. Try the packed manifest
   through `path:`, then upload the files.

## The CLI

| Command | Does |
| --- | --- |
| `heph tool plugin list` | Lists every registered plugin (see below). |
| `heph tool plugin pack <dir>` | Publishes a development manifest (see [`pack`](#pack)). |
| `heph tool plugin add <manifest-url>` | Checks a published manifest, and writes its `url:` entry into `.hephconfig` (see below). |
| `heph tool plugin check <name\|dir\|manifest\|url>` | Checks a plugin, loads it, and says what is wrong (see below). |
| `heph tool resolve-plugins` | Loads every configured plugin, and fetches its start-up assets. `--force` fetches them again. |
| `heph tool gc` | Among other things, removes unused store entries (see [The plugin store](#the-plugin-store)). |

**`list`** fetches what it needs to load the plugins, and never a lazy asset. It
shows, for each plugin:

- its version, or `(builtin)`;
- where its `manifest` is;
- its `code`: the assets that `entries` names, which are the plugin itself;
- its description;
- a `runs on` line per host that it runs on, with the plugin that provides the
  host, and its `requires`;
- each component, under the name that a BUILD file uses, with `(on <host>)` when
  the plugin runs on several hosts;
- a `host` line per host that it provides for other plugins;
- each `entries` key that this heph skips;
- each other `asset`.

For its code and for an asset, `list` shows the file, the platform it is for, and
whether it is downloaded. It shows only the name of a file beside the manifest. A
`local` plugin shows `local (live)`.

Other lines say how the plugin connects to this heph:

- A native plugin has a `status` line with the protocol number that it shares with
  this heph. The status is `ok`, or `partial` when a feature is off between the
  two. Each such feature has an `off` line. It says why the feature is off, what
  the effect is, and which side to upgrade.
- A plugin that this heph refuses has a `refused` line.
- A plugin that does not load for another reason has a `failed` line that says
  why. For example, heph cannot fetch or read its manifest, or an option is wrong.

`list` still lists the other plugins, and exits 0. If heph did not read a plugin's
manifest, `list` shows the place of the manifest instead of the plugin's name.

**`add`** takes the manifest's url and no flags of its own. It fetches the
manifest, never an asset. It checks the manifest against this heph: each host and
its `requires`, the entries, and a variant of every start-up asset for this
platform. Then it prints:

- `plugin <name> <version>`, and the description;
- one `runs on <host> <kinds>` line per host;
- one `plugin <name> <version> (<manifest>) runs it and sees its options and
  credentials` line per plugin that the new one runs on, directly or through
  another plugin;
- one `skipped "<key>"` line per `entries` key that this heph does not know;
- the trust statement: installing a plugin trusts its author with code execution;
- `added to <config file>: url <url>, checksum
  sha256:…`.

`add` writes the entry by these rules:

- It appends the `url:` entry, with the manifest's checksum, at the end of the
  `plugins:` list. The rest of the file stays as written. `add` writes only if the
  file parses back with exactly that entry added. Otherwise it prints the entry
  for you to paste.
- It writes nothing if it refuses the manifest. It also writes nothing for a
  manifest on this machine, and shows the `path:` entry to add.
- It refuses a plugin whose name is already loaded. To pin another version, remove
  the plugin's entry first.
- It replaces the `url:` entry of the plugin if this heph refuses that release, or
  if the entry has no checksum. The entry gets the new url and checksum. Its
  `options:` and every comment stay (`replaced in
  <config file>: …`).
- A profile overrides an entry by repeating its url. So `add` replaces the entry
  in `.hephconfig` and in the file of each profile in `HEPH_PROFILES`. It names
  any other profile that still has the old entry.
- It never replaces a `path:` entry.
- It names the other entries that have no checksum.

`add` has no `--json`. After you add the plugin, `heph tool plugin list --json`
shows it.

**`check`** takes one of these:

- the name of a plugin in `plugins:`;
- a plugin directory, or its manifest;
- the url of a published manifest, which `check` fetches (at most 1 MiB).

For a bare name, `check` first looks for a configured plugin, and checks it with
its `options:`. If there is none, the name is a path. Write `./node` for the
directory.

`check` checks the manifest as `pack` does, the known `os`, `arch` and `encoding`
lists included, but it accepts more:

- It does not refuse a key that this heph does not know. It lists such a key in
  `entries` or in a `host` as skipped, and ignores any other, as heph does at load.
- It accepts the relative urls of a published manifest, and only warns on a plain
  `http` url.
- It does not need the file of a variant for another platform.

A manifest that does not parse, or that fails one of the other checks, is an
error.

Otherwise `check` loads the plugin into an empty workspace:

- It fetches the start-up assets of a url manifest and nothing else. A `local`
  plugin needs no fetch.
- It also loads the plugins whose hosts the plugin runs on, as `plugins:` has
  them. Without one of them the check fails, after it has said what it can.
- It evaluates every module of a Starlark plugin, and reports the first error with
  its `@<name>/<relpath>:<line>`.
- It exits 1 for a plugin that this heph refuses.

The text output of `check` has:

- a `status` line for a native plugin, as in `list`, with an `off` line for each
  feature that is off, and a `not
  implemented` line for each feature that a component does without;
- the `code` and `asset` lines of `list`, each with the other platforms that the
  asset has a file for;
- for each host that the plugin provides, the kinds that it runs and what it
  accepts as `requires`. If the host passes heph's protocol on, the output also
  says which optional parts of it;
- each key in the manifest's `host` that this heph skips;
- at the end, `loads`, or `loads, and every module evaluates` for a Starlark
  plugin.

`check --json` prints one record `{name, version, manifest,
checksum, skipped_entries, assets: [{name, startup, platforms}], warnings,
error, status, refused, runs_on, description, skipped_host_keys, hosts}`:

- `status` is `ok`, `partial`, `refused` or `failed`. `failed` means that the
  plugin did not load, for the reason in `error`.
- `refused`, `runs_on`, `description` and `hosts` are those of
  `heph tool plugin list --json`.
- `skipped_host_keys` holds the skipped keys as `{host, key}`.
- `skipped_entries` holds the `entries` keys that this heph does not know.
- `checksum` is set only for a url.
- A platform is `linux/amd64` or `all`.
- `error` is `{at, module, missing_host, message}`, or `null` on success. It is
  also the command's failure, so `check` prints the record and then exits non-zero.

`heph tool plugins` does not exist any more, and has no alias. Use
`heph tool plugin list`. Its `--json` has the keys of the old command, with the
same meaning: `name`, `source`, `provider`, `drivers`, `functions`, `runners`,
`hooks`, `cache_backends`, `presenters`, `sources`. It adds these keys:

- `version`, `description`, `manifest` and `local`;
- `runs_on`: the hosts that the plugin runs on,
  `{name, plugin, version, requires, kinds}`, sorted by name. `requires` is in the
  format of its host, so read it by `name`;
- `hosts`: each host that the plugin provides, `{name}`;
- `skipped_entries`: the `entries` keys that this heph does not know. heph does
  not load their components;
- `assets`: `{name, startup, fetched, url, platform}`.

See [JSON_OUTPUT.md](JSON_OUTPUT.md).

`heph inspect functions --json` shows, for each function:

- its `plugin`, `name` and `signature`;
- the plugin's `version`;
- the `host` that runs the plugin's `functions` entry;
- its `source`, for a Starlark function (`@node/src/functions.star:12`);
- `local`.

For a builtin's function, `version`, `host` and `source` are `null`. The rows are
sorted by plugin, then by name, and hold no path on disk.

### `pack`

`heph tool plugin pack <dir>` reads the development manifest in `<dir>`. That is
the one file named `plugin.json` or `plugin-*.json`. You can also name a manifest
file directly. `pack` publishes every `local` asset under its own name:

- It writes a directory as `tar+zstd` (or plain `tar`, on request), and checks
  every tree rule. A `local: "."` leaves out the manifest and `pack`'s own output
  directory.
- It writes a file as `zstd`, and takes `executable` from the file's mode.

`pack` uses a high zstd level: a library of 27 MB becomes 6.4 MB in about 5
seconds. If the file of a variant is not there, `pack` fails and names the asset
and the platform.

It writes these files into the output directory (by default `dist/` beside the
manifest):

| File | What |
| --- | --- |
| `plugin-<plugin>-<asset>.<ext>` | An asset with no platform |
| `plugin-<plugin>-<asset>_<os>_<arch>.<ext>` | One platform's variant |
| `plugin-<plugin>.json` | The published manifest, with `manifest: 1`. Every asset has a `url`. `pack` fills in the encoding and checksum of each file that it writes. The urls of the files that `pack` writes are relative by default. `pack` copies `entries` as written, except the `requires` of a native host (below) |
| `plugin-<plugin>.json.sha256` | The manifest's checksum, `sha256:<hex>`. It is the value that `.hephconfig` pins |

A native plugin's development manifest can leave out the `requires` of
`core.native`. `pack` then opens this platform's library, which runs code of the
library. It writes [what the library requires](#what-a-library-requires) into the
published manifest.

- If the manifest has a `requires`, it must match the library. Otherwise `pack`
  refuses it and says what the library requires.
- `pack` refuses a library that is older than the protocol, whatever the manifest
  says. Rebuild the library.
- `pack` cannot open the library if the manifest has no variant for this platform,
  or if something that the library links with is missing. Then `pack` publishes
  the `requires` of the manifest, with a warning that it did not check it. If the
  manifest has none, or one that heph does not read, `pack` fails and names the
  platforms to pack on.

A `path:` entry on the development manifest, and `check`, need no `requires`
either. heph reads it from this platform's library in the same way, and the
library must be a `local` file. If the manifest has a `requires`, it must match
the library here too. A manifest from a `url:` always has it.
`heph tool probe-native <library>` prints it.

The extension follows the encoding: `zstd` → `.zst`, `tar+zstd` →
`.tar.zst`, `tar` → `.tar`. The `plugin-<plugin>-` prefix lets one GitHub release
hold several plugins. `pack` prints every file that it wrote and "upload these
together with the manifest".

- With a base url, `pack` writes absolute urls, for assets hosted elsewhere.
- `pack` copies a variant with an absolute `https` url into the published manifest
  as written, and does not fetch it. So a plugin can use another project's
  released file (protoc) without publishing a copy. To publish a copy of a
  third-party file instead, name it with `local`.
- `pack` refuses:
  - a relative or plain `http` url;
  - a url for a native plugin's library, because `pack` must open the library;
  - a key that it does not know, in `entries` or anywhere else;
  - an asset whose variants mix files and directories;
  - any `os`, `arch` or `encoding` outside the known lists;
  - two outputs with one file name:
    `pack: assets b and b_linux_amd64 both write plugin-p-b_linux_amd64.zst; rename one`.
- Before `pack` writes anything, it parses the published manifest back. So it never
  writes a manifest that the loader would refuse.

Flags:

| Flag | Does |
| --- | --- |
| `--out <dir>` | Where the files go. The default is `dist/` beside the manifest |
| `--encoding tar+zstd\|tar` | How `pack` writes a directory asset (default `tar+zstd`). A file is always `zstd` |
| `--version <version>` | Publish this version, not the one in the development manifest, which stays as it is |
| `--base-url <url>` | Write absolute urls `<url>/<file>` instead of relative ones |
| `--json` | Print one record `{name, version, manifest, checksum, files, warnings}`. `manifest` is the published manifest's path under `--out`, and `checksum` its `sha256:<hex>`. Each of `files` is `{path, kind, asset, platform, encoding, checksum}` with `kind` `asset`, `manifest` or `checksum` |

`pack` writes a warning to stderr for a plain `http` `--base-url`, and for a
`requires` for another plugin's host. `pack` reads no workspace, so it can't ask that host.
`check` does ask it.

### Native plugin releases

`pack` releases heph's own native plugins, as it does anyone's. The crate of each
has a development manifest, `plugin.json`, beside its `Cargo.toml`. That manifest
has the plugin's `entries`, and `lib` with a `local` variant for each platform
that heph supports. A test in the crate, `plugin_testkit::release_manifest`,
compares the manifest with the components that the plugin creates.
`tests/root/ci_gate.rs` fails for a released plugin without that test.

One GitHub release has them all. A library has the name that `pack` gives it,
`plugin-go-lib_linux_amd64.zst`. A manifest is `plugin-go.json`, with its checksum
in `plugin-go.json.sha256`.

The go plugin also has a tool of its own, `heph-govet`, in the lazy asset
`govet` ([GO_LINT.md](GO_LINT.md)). CI builds it for every platform, as
`local` directories beside the manifest, and `pack` makes the archives.

There are two ways to install these plugins under `~/.heph/plugins/<name>/`, for a
`path:` entry on `plugin-<name>.json` there:

- `install-<name>-plugin`, in the devenv shell, builds the library from your
  checkout and puts the crate's `plugin.json` beside it. For `go` it builds
  `heph-govet` too.
- `scripts/install-release-plugins.py` downloads each released manifest and its
  assets for this platform, so heph finds their relative urls on disk.

A new major version of the SDK may change its source API. So an author who chooses
to upgrade may have to edit code. This affects no plugin that is already built
(see [PLUGIN_PROTOCOL.md](PLUGIN_PROTOCOL.md)).

## Trust and hermeticity

- **Installing any plugin trusts its author with code execution.** A Starlark
  plugin is not safer. It does no I/O at evaluation, but it declares targets that
  run arbitrary commands in every package that calls it. `add` says so as it
  installs.
- **Checksums cover everything.** `.hephconfig`'s checksum pins the manifest. The
  manifest pins each asset's checksum, its hosts and its entries. For every host,
  heph uses an asset fetched by url only if its bytes match. It checks this before
  it decodes them.
- **`local` assets** appear only in a `path:` manifest and stay inside its
  directory.
- **Nothing about a plugin reaches a def hash by itself.** This holds for its
  version, its host, an asset's store key, its url and its path.
  - heph hashes a function's output as the targets that it declares. So a plugin
    release changes no key if it changes no declared target and no asset that its
    targets use.
  - A driver puts what its outputs depend on into its def hash.
  - The hashout of a `//@heph/plugin` asset target is in its consumers' keys, as
    any dep's is.
- **A host is responsible for its guests.** It sees all that they get, and heph
  can't check that it keeps them apart.
- **No absolute path** reaches a Starlark value, a declaration or a Starlark
  error. Modules have names like `@<plugin>/<path>`. A native plugin holds
  absolute paths, so it must keep them out of hashes and outputs (see
  [`ctx.asset`](#in-process-ctxasset-native-plugins)).
- **A `local` native plugin's code is in no key.** That is the reason for the rule
  in [Remote-cache writes and `local` plugins](#remote-cache-writes-and-local-plugins).

## Coming from an older heph

heph refuses every plugin that is older than its plugin protocol. A command that
loads the plugins fails and names each of them:

```
plugin "go" 0.9.0 (manifest <src>) was built before heph's plugin protocol. Replace its entry in .hephconfig: heph tool plugin add <url of a release made for this heph>
```

Run that command once per plugin, with the url of the new release's
`plugin-<plugin>.json`. In each file that the message names, it changes the url
and checksum of the entry and nothing else, so `options:` stay. You can replace
the plugins in any order. `add` works while heph still refuses other plugins.

Do not only replace the version in the old url. Older releases of heph's own
plugins have the name `heph-<plugin>-plugin.json`, and current ones have
`plugin-<plugin>.json`. Change a `path:` below `~/.heph/plugins` in the same way.

- `heph tool plugin list` works too, and shows which plugins are left.
- `add` changes a profile (`ci.hephconfig`) with its own entry for the plugin only
  if the profile is in `HEPH_PROFILES`. If `add` finds one that is not, it says
  so. Run the same command again with `HEPH_PROFILES=ci`.
- You build a plugin with a `path:` entry on this machine, so rebuild or repack it.
- `heph tool gc` and `heph tool resolve-plugins` fail with the same message until
  you replace every plugin, and remove nothing.

## Migrating from the old manifest

The current manifest format does not accept old manifests. A manifest is older
than the protocol in two cases:

- It is in the old format, with no `manifest` field, and with `artifacts`.
- The `requires` of its `core.native` host is a version string.

For a plugin's author:

- heph refuses a `url:` entry without `checksum:`.
- Rebuild a cdylib with an SDK that has the
  [plugin protocol](PLUGIN_PROTOCOL.md). Pack it with
  [`heph tool plugin pack`](#pack), which writes the new manifest.
- The old `compressed` alternates do not exist any more. Each variant has one
  `encoding`.
- `heph tool plugin list` replaces `heph tool plugins`.
- `HEPH_VERIFY_PLUGINS` does nothing.
- heph does not use the old cache under `~/.heph/plugins/<os>-<arch>/`.
  `heph tool gc` removes it.

heph refuses a manifest of a newer format with "this heph reads up to 1;
upgrade heph". A later kind of component is a new `entries` key, and a later field
is a new key. An older heph ignores both. What an older heph must not miss goes
into `requires` or into a new `manifest` number. So does a new meaning of a key
that it knows. `pack` writes the lowest number that can express the manifest, so a
publisher does not exclude older hephs by accident.
