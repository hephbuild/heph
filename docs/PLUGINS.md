# Plugins

A plugin is a **manifest**: a JSON file that gives the plugin's name and
version, the files it ships (`assets`), which file serves which component
(`entries`), and the **host** that runs each entry. Every plugin that is not
compiled into heph has this one shape, whatever it is written in:

- a **native** plugin is a cdylib, run by the engine's own host, `core.native`;
- a **Starlark** plugin is a tree of `.star` files, run by the builtin
  `buildfile` plugin's host, `buildfile.starlark`. Its public `def`s become
  `heph.<plugin>.<fn>`, which BUILD files call to declare targets on drivers
  that already exist: a team writes the paved road once, and every package
  takes it with one call;
- a plugin can also run on a host that **another plugin** provides, and be
  written in whatever that one reads. See
  [A plugin on another plugin's host](#a-plugin-on-another-plugins-host).

A user installs either kind the same way: one `plugins:` entry in
`.hephconfig` naming the manifest by `url:` (with its `checksum:`) or by
`path:`. The manifest names the hosts; the user never does.

In this version a Starlark plugin contributes **functions only**. Providers,
drivers, hooks, runners, credential presenters and sources, and remote cache
backends come from native plugins.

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
| A cdylib's release manifest | `tools/pluginmanifest` |

How a function is written, called and kept pure is in
[PLUGIN_FUNCTIONS.md](PLUGIN_FUNCTIONS.md). How heph and a native plugin talk,
and how to add to that, is in [PLUGIN_PROTOCOL.md](PLUGIN_PROTOCOL.md). This doc
is about what a plugin is, how it is published and installed, and the files it
ships.

## The manifest

A Starlark plugin, as `heph tool plugin pack` publishes it. One asset, `src`,
with no `os`/`arch`, so it serves every platform; its encoding is a zstd
tarball, so it unpacks as the directory `src/`. `entries.functions` names a
file inside it.

```json
{
  "manifest": 1,
  "name": "node",
  "version": "0.3.1",
  "host": { "name": "buildfile.starlark", "requires": 1 },
  "entries": { "functions": "src/functions.star" },
  "assets": {
    "src": [
      { "url": "node-src.tar.zst", "encoding": "tar+zstd", "checksum": "sha256:e3b0…" }
    ]
  }
}
```

A native plugin, as `tools/pluginmanifest` writes it. `lib` is the library,
one variant per platform; every `entries` value names it. `templates` is one
archive for every platform, and `protoc` a binary the plugin's targets run,
one zip per platform from its upstream release.

```json
{
  "manifest": 1,
  "name": "go",
  "version": "0.42.0",
  "host": { "name": "core.native", "requires": { "protocol": [1, 1] } },
  "entries": { "providers": "lib", "drivers": "lib", "functions": "lib" },
  "assets": {
    "lib": [
      { "os": "darwin", "arch": "arm64", "encoding": "zstd", "checksum": "sha256:41aa…",
        "url": "heph-go-plugin_darwin_arm64.dylib.zst" },
      { "os": "linux", "arch": "amd64", "encoding": "zstd", "checksum": "sha256:c07e…",
        "url": "heph-go-plugin_linux_amd64.so.zst" },
      { "os": "linux", "arch": "arm64", "encoding": "zstd", "checksum": "sha256:5b19…",
        "url": "heph-go-plugin_linux_arm64.so.zst" }
    ],
    "templates": [
      { "encoding": "tar+zstd", "checksum": "sha256:a7f2…", "url": "heph-go-plugin-templates.tar.zst" }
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
| `manifest` | Format version | Must be `1`. Read before anything else, so a manifest of a later format is reported as that, not by what this heph cannot read in it. |
| `name` | The plugin's `heph.<name>` namespace | `[a-z_][a-z0-9_]*`, unique across every plugin. `core`, `plugin` and `heph` are reserved, as is every builtin's name. |
| `version` | The plugin's own version | Shown in messages and `heph tool plugin list`. Never hashed. |
| `description` | What the plugin is, in one line | Optional. `add`, `check` and `list` show it, with control characters escaped and at most 200 bytes of it. Never hashed. |
| `host` | The plugin's default host, `{ "name", "requires" }`, and optionally `url`: where the manifest of the host's plugin is published | Runs every entry written as a plain path. Required when an entry is a plain path; refused when no entry uses it (unless an entry is skipped, which may be the one). |
| `entries` | Which plugin path serves each component kind, and on which host: `providers`, `drivers`, `functions`, `hooks`, `runners`, `presenters` and `sources` (credentials, see [CREDENTIALS.md](CREDENTIALS.md)), `cache_backends` (remote cache backends), `hosts` (see [Writing a host](#writing-a-host)) | At least one. A key this heph does not know is skipped (below). A plain path runs on the default `host`; an object `{ "host": {…}, "path": "…" }` runs on its own host. |
| `assets` | The files the plugin ships: asset name → variants | At most 1,000. See [Assets](#assets). |

A plugin has at most one provider, and needs none: one with only a driver, or
any other kind alone, is a whole plugin.

An `entries` key this heph does not know is skipped, whatever its value: a
later heph may add a kind of component, and the rest of the plugin still
works on this one. A plugin with no kind this heph knows loads and provides
nothing. `heph tool plugin list`, `check` and `add` name what is skipped, and
`pack` refuses it, so a misspelled kind is not published.

Any other key this heph does not know is ignored too, at every level and
whatever its value, so a misspelled optional key counts as left out. Loading
says nothing of it; `check` names the ones inside a `host` object. `pack`
refuses it by its path, and publishes nothing:
`key "assets.src[0].encodng" is not known to this heph, which ignores it at
load; correct or remove it, or use a heph that knows it`. What an older heph
must not miss goes into `requires`, which the host judges.

A key heph knows is refused when it is missing or its value is wrong, and so is
a manifest over 1 MiB. Of a key given twice in `assets` or `entries`, the last
one counts. A manifest wrong in two ways reports the first failed check in this
order: format version, each known key's form, the plugin's name, assets,
entries, then (at load) hosts, kinds, `requires`, and the selected variant's
platform, encoding and url.

### Hosts

`host.name` names a host component, `<plugin>.<local>` like a driver.
`host.requires` is what the plugin needs from that host, in the host's own
format; the host checks it before any asset is fetched. A form the host does not
know is refused, with a hint to upgrade heph: a later heph may add one.

| Host | Owner | `requires` | Kinds it runs |
| --- | --- | --- | --- |
| `core.native` | The engine | An object, `{"protocol": [1, 1], "needs": ["runtime_read"]}`: see [below](#what-a-library-requires) | Every kind |
| `buildfile.starlark` | The builtin `buildfile` plugin | An integer API level, today `1`. A level-N host runs every plugin of level N or lower unchanged | `functions` |
| `<plugin>.<local>` | Another plugin in `plugins:` | Its own format: see its docs. `heph tool plugin check <plugin>` says it in short | What it says; `check` lists them |

Every entry a plugin runs on `core.native` names the same file: one library
is one plugin. The library's other assets are data it reaches as
`//@heph/plugin` targets or through `ctx.asset` (see
[Files a plugin ships](#files-a-plugin-ships)).

### A plugin on another plugin's host

Say the plugin `text` provides the host `text.lines`, and `greet` runs on it.
To use `greet`, install both, in any order:

```yaml
plugins:
  - builtin: buildfile
  - url: https://h/greet-plugin.json
    checksum: sha256:41d7…
  - url: https://h/text-plugin.json
    checksum: sha256:9be0…
```

From there on `greet` is a plugin like any other: a BUILD file calls
`heph.greet.hello()`, and its options are on its own entry.

- **Without `text`, `greet` doesn't load.** The error says which plugin to add,
  and where to get it if `greet`'s manifest has a `host.url`. heph never fetches
  that address itself.
- **You trust `text` with all that `greet` gets:** its options, its files and its
  credentials, secrets included. `heph tool plugin add` names every plugin below
  the new one.
- **An error starts with the plugin it is about:** `plugin "greet" 0.3.0 (on host
  "text.lines" of plugin "text" 1.0.0): …` is `greet`'s, and `plugin "text" 1.0.0
  (…) is not a usable heph plugin: its host "lines" did not say whether it can
  run the plugin "greet": …` is `text`'s.

`greet`'s manifest:

```json
{
  "manifest": 1,
  "name": "greet",
  "version": "0.3.0",
  "description": "Greetings for BUILD files",
  "host": { "name": "text.lines", "requires": 1, "url": "https://h/text-plugin.json" },
  "entries": { "functions": "words" },
  "assets": { "words": [ { "checksum": "sha256:c21b…", "url": "greet-words.txt" } ] }
}
```

### What a library requires

On `core.native`, `requires` says what the library says of itself when heph
connects to it:

- `protocol`: the lowest and the highest protocol number it speaks.
- `needs`: the features of heph's it cannot do without. Left out if there are
  none.

A plugin that this heph cannot satisfy is refused before any of its assets is
downloaded, and the message names the side to upgrade. heph goes on with the
other entries and then fails once, with every plugin that it could not load, in
the order of `plugins:`. A plugin on a host whose own plugin is not loaded says
so by the host's name (`host_refused`); one whose host nobody has says which
plugin to add; plugins that run on each other's hosts are named with the circle
they form. Once the library is
there it has the last word, and a manifest that says something else of it is
refused with what differs: repack the plugin. A key that heph does not know
inside this object is skipped, as one in `entries` is, so a later heph can add
one without shutting an earlier one out. These two keys stay as they are.

A version string there, like `"0.28.0"`, is from before heph's plugin protocol:
see [Migrating from the old manifest](#migrating-from-the-old-manifest).

### One plugin on several hosts

An entry can name its own host, so one plugin can ship a native driver and the
Starlark functions that declare targets on it:

```json
{
  "manifest": 1,
  "name": "proto",
  "version": "1.2.0",
  "host": { "name": "core.native", "requires": { "protocol": [1, 1] } },
  "entries": {
    "drivers": "lib",
    "functions": { "host": { "name": "buildfile.starlark", "requires": 1 }, "path": "star/functions.star" }
  },
  "assets": {
    "lib": [
      { "os": "darwin", "arch": "arm64", "encoding": "zstd", "checksum": "sha256:9d4c…", "url": "proto-lib_darwin_arm64.zst" },
      { "os": "linux", "arch": "amd64", "encoding": "zstd", "checksum": "sha256:1f6a…", "url": "proto-lib_linux_amd64.zst" },
      { "os": "linux", "arch": "arm64", "encoding": "zstd", "checksum": "sha256:e85b…", "url": "proto-lib_linux_arm64.zst" }
    ],
    "star": [ { "encoding": "tar+zstd", "checksum": "sha256:3ac7…", "url": "proto-star.tar.zst" } ]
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
  asset tree; the plugin is one `heph.<name>` namespace and is registered
  entirely or not at all.
- **One spelling per entry.** An entry object whose host is the default host is
  refused: write it as the plain path. A default `host` no entry uses is
  refused too.
- **One `requires` per host.** Entries on the same host state the same
  `requires`, compared as JSON values (`1` and `1.0` differ).
- **One host per kind.** A kind comes from one entry, so a plugin cannot have
  both native and Starlark functions.
- **Exactly the kinds listed.** Each entry's kind must be one its host runs,
  checked before any download, and each host must return exactly the kinds of
  its own entries, in both directions.
- **Fail fast.** Hosts run once per plugin, in bytewise name order
  (`buildfile.starlark` before `core.native`), and the first failure stops the
  plugin: a broken Starlark module fails before any `dlopen`.

Each host writes `requires` in its own format, so `"0.28.0"` and `1` sit side
by side.

## Assets

`assets` maps each asset's name to its variants. The name is the asset's place
in the plugin's namespace: a file encoding gives the file `<name>`, an archive
encoding the directory `<name>/`. Two assets never share a path.

| Field | Meaning | Rule |
| --- | --- | --- |
| name (the key) | The asset's name and place | `[a-z0-9][a-z0-9._-]*`, at most 64 bytes |
| `url` / `local` | Where the variant comes from | Exactly one. A `url` is absolute, or relative to the manifest (see [Relative urls](#relative-urls)). `local` is a path relative to the manifest's directory, without any `..`, used in place |
| `checksum` | `sha256:` + 64 lowercase hex, of the bytes as fetched | Required on `url`, for every host, `core.native` included; checked before any decoding. Refused on `local` |
| `os`, `arch` | The platform the variant is for, in Go's spelling: `darwin`/`linux`, `amd64`/`arm64` | Both or neither |
| `encoding` | How the fetched bytes become files | `identity` (default), `zstd`, `gzip`: one file. `tar`, `tar+zstd`, `tar+gzip`, `zip`: a directory. Never sniffed. Refused on `local` |
| `executable` | A file encoding's file is `0555`, not `0444` | Default `false`. Refused on an archive encoding and on `local`, whose mode is the file's own |

- **Variants.** Either exactly one variant with no `os`/`arch`, which serves
  every platform, or at most one per platform; mixing the two is refused. All
  variants of an asset are the same kind (all file encodings or all archive
  encodings), so a path into it is valid on every platform or on none.
- **Selection.** Each asset takes this platform's variant, or its one
  platform-less variant. A variant for a platform this heph does not know
  (`freebsd`) is skipped, so a later platform breaks no older heph.
- **`local` is for development.** A `local` asset is refused in a manifest
  fetched by `url:`. A manifest with `local` assets can have `url` ones beside
  them, for another project's files; those urls are absolute, since a file
  beside the manifest is named with `local`.
- **Start-up and lazy.** The assets `entries` names are the **start-up**
  assets: each must have a variant for this platform before anything is
  downloaded (`plugin "go" 0.42.0 (manifest …) has no asset lib for
  linux/arm64`), and they are fetched at load, in parallel. Every other asset
  is **lazy**: fetched when a target that depends on it is staged, or through
  `ctx.asset`. A lazy asset with no variant for this platform fails at use
  (`plugin "go" has no asset protoc for linux/arm64`), and the plugin still
  loads.
- **Unknown values.** An `encoding` or url scheme this heph does not know is
  refused on the variant this platform selects, before any download, with
  "upgrade heph". Another platform's variant is not looked at.
- **Archives are hostile input.** They unpack through `crates/archive` with
  every rule in [ARCHIVE.md](ARCHIVE.md), plus the tree rules: no symlinks,
  hardlinks, devices or fifos; UTF-8 names, a component at most 255 bytes and
  a path at most 1,024; no two paths equal after NFC normalization or case
  folding, on every platform (so a plugin published from Linux does not break
  on macOS); at most 10,000 entries and 2 GiB per asset, counted while
  downloading and decoding.

### Plugin paths

A file in a plugin's namespace is named by a **plugin path**: `<asset>` for a
file asset, or `<asset>/<relpath>` for a file inside an archive asset. The
part before the first `/` is the asset name; each relpath segment is
non-empty, not `.` or `..`, and holds no `\`, NUL or control character.
`entries`, `load()`, `heph.plugin.file`, the SDK's `plugin_file` and the
`//@heph/plugin` address all take this one form, matched byte for byte against
the asset's recorded file list, never the filesystem.

An archive asset without a relpath, a relpath on a file asset, and an unknown
asset are refused where the path is written:

```
plugin "x" (manifest <src>): entries.functions names src, an archive asset; name a file inside it, src/<relpath>
plugin "x" (manifest <src>): entries.functions names lib/x, but lib is a file asset; name it lib
plugin "x" (manifest <src>): entries.functions names asset "srcs", which the manifest does not list
```

## Relative urls

A `url` with a scheme is absolute: `https` or `http`. `pack` and `check` warn
on `http`.

A `url` without one is **relative to the manifest**: `node-src.tar.zst` is the
file beside it, and `../v0.3.0/x` reaches another directory. This is what
lets a release directory be mirrored unchanged: moving it changes only the
`url:` in `.hephconfig`, never its checksum.

- **Resolution** is that of a link in a web page (the
  [URL standard](https://url.spec.whatwg.org/)): `x`, `../x`, `/x` on the same
  host, `//host/x` with the same scheme, `%20` and a query of its own. A `..`
  above the root stays at the root.
- **Refused:** an empty url, and a `:` or `@` before the first `/`, since
  `user:password@host/x` is an absolute url without its scheme. Write
  `./@scope/x` for a directory named `@scope`.
- **The base** of a `url:` manifest is the `url:` as written in `.hephconfig`,
  **never a redirect target**: GitHub redirects every release download to a
  signed storage url that expires. Its query is not passed on, and its userinfo
  only to its own host. The base of a `path:` manifest is its path as
  `.hephconfig` resolves it (`~/` expanded, a relative path joined to the
  workspace root).
- **In a `path:` manifest** a relative url names a file beside the manifest.
  heph reads it, checks its checksum, and stores it like a download: copied
  once, never used in place, so an edit to that file afterwards is not seen
  (the store is keyed by the checksum). Live editing is what `local` is for.
- **Hashes.** No url, as written or resolved, reaches a hash, a store key, a
  store path or an output.
- **Messages** show a url as resolved, `asset src (https://…/node-src.tar.zst)`,
  and every url in a message or in `--json` without its userinfo, query and
  fragment. A url that is refused is not shown.

## Installing a plugin

```yaml
plugins:
  - builtin: buildfile        # provides the buildfile.starlark host
  - url: https://github.com/acme/heph-node/releases/download/v0.3.1/node-plugin.json
    checksum: sha256:0c4f…
    options: { package_manager: npm }
  # while developing the node plugin, instead of the url: entry above:
  # - path: ../heph-node/plugin.json
```

| Key | Meaning |
| --- | --- |
| `url:` | A published manifest. Needs `checksum:`, the sha256 of the manifest's bytes: `plugins entry <url> has no checksum; run heph tool plugin add <url>, or copy the checksum from the release's .sha256 file, or remove the entry`. The checksum pins the manifest, and through it every asset's checksum, the hosts and the entries. |
| `checksum:` | `sha256:<hex>`; only on a `url:` entry. |
| `path:` | A manifest on disk, read on every run. `~/` is expanded and a relative path is joined to the workspace root, not the cwd. The only kind of entry whose manifest may have `local` assets. |
| `options:` | The plugin's options, handed to every host the plugin uses. |
| `remote_cache_writes: true` | Only on a `path:` entry; see below. |

A `host:` key is refused: the manifest names the host of each entry.

Plugins register in `.hephconfig` order, whatever their hosts: always-on
builtins, then `builtin:` entries, then `path:`/`url:` entries in the order
written. That is the order in which they are asked. It does not have to follow
the hosts: a plugin may be listed before the one whose host it runs on, and is
loaded once that one is.

**Nobody writes a checksum by hand.** `heph tool plugin add <manifest-url>`
writes the `url:` entry with its checksum, and `pack` writes the checksum
beside the manifest it publishes, as `<plugin>-plugin.json.sha256`
(`sha256:<hex>`, the `.hephconfig` spelling).

### Which source do I use

| You are | `.hephconfig` | The manifest's assets | Checked |
| --- | --- | --- | --- |
| Writing the plugin | `path:` to your checkout's manifest | `local`, e.g. `{ "local": "." }` | Nothing: used in place, live, edits show on the next run |
| Trying a release before publishing it | `path:` to `pack`'s output manifest | relative `url`s, beside it | Each asset's checksum; copied into the store once |
| Using a published plugin | `url:` + `checksum:` | relative or absolute `url`s | The manifest's checksum, then each asset's |

Develop with `local`, run `pack`, try the packed directory through `path:`,
then publish and install by `url:`.

### Remote-cache writes and `local` plugins

A `local` asset is in no cache key. So while a plugin provides **drivers or
runners** and has a `local` asset, heph refuses remote-cache **writes** for the
run (reads are kept), and says why once:

```
remote cache writes are off: plugin "proto" provides drivers or runners and has a local asset, which no cache key covers; set remote_cache_writes: true on its plugins entry to keep them
```

Any `local` asset that this platform takes counts, not only the one that an
entry names: a released library may read the `local` file beside it, and heph
does not know whether it does.

Without this, a development driver's outputs would be pushed under the keys
of the released one. A plugin that provides neither, such as one with functions
only, does not turn writes off: its functions are hashed as the targets they
declare.
The opt-in is per plugin, so trusting one local plugin does not open the cache
to another:

```yaml
plugins:
  - path: ../heph-proto/plugin.json
    remote_cache_writes: true
```

The same goes for a plugin whose drivers or runners run on the host of a plugin
with a `local` asset, since what that host does is in no key either. The warning
then names the host's plugin, and the switch goes on that one's entry. What was built with
a `local` host stays in the local cache after you go back to its release.

## The plugin store

Every asset fetched by url, and every `url:` manifest, is kept in the plugin
store:

```
~/.heph/plugins/store/v1/
  sha256-<key>/          # the asset's files, read-only (files 0444 or 0555, dirs 0555)
  sha256-<key>.files     # each file's relpath, sha256 and exec bit, sorted by bytes
  sha256-<key>.ready     # written last: the entry is complete and verified
  sha256-<key>.lock      # held shared while an engine uses the entry
```

- **Content-addressed.** The key is a sha256 over the variant's `encoding`,
  `executable`, `checksum`, and the unpack version of each decoder the encoding
  uses. Neither the url nor the asset or plugin name is in it, so the same
  bytes are stored once, across plugins and platforms, and a re-published url
  can never serve a stale asset. A `url:` manifest is keyed by its
  `.hephconfig` checksum.
- **Verified once.** An entry is built under an exclusive lock: download,
  check the checksum before decoding, decode with the tree rules, record each
  file's digest, then `.ready`. Once `.ready` exists the bytes are trusted, as
  `<home>/cache` is, and never re-hashed at use. At most 8 downloads run at
  once.
- **Retried.** A download that fails before its first byte, in a way that can
  pass (a 5xx or 429, no connection, a timeout), is tried again after 1s, 2s
  and 4s, at start-up and on demand alike (`hplugin_store::download`).
- **Told.** The download of a lazy asset has build events
  (`crates/core/src/events.rs`): `PluginAssetDownloadStart`, `…Progress` (at
  most 4 a second), `…Retry` and `…End`, all with the download's `id`, and
  `PluginAssetWaitStart` / `…End` for each target that waits for it. None
  holds a url, and an asset already in the store has none. They are recorded
  in the session. Hooks are not sent them. A download that a plugin asked for
  through `ctx.asset` names no waiting target, and every request then running
  hears of it. The TUI shows a download on each target that waits for it, or
  on the status line if none does; the CI output has a line when it starts and
  when it is retried; the in-flight report counts it.
- **Held while used.** An engine holds each start-up asset for the plugin's
  life and each lazy one from its first fetch until it ends, so no clean
  removes an asset from under a running heph or LSP.
- **Offline.** Once the manifest and the assets a run uses are in the store,
  the run makes no network call. A lazy asset nothing uses is never fetched.
- **`local` assets** are not stored: they are read in place. Where heph needs
  a digest of a `local` file (`heph tool plugin list`), it caches it under
  `~/.heph/plugins/local-digests/`, against the file's device, inode, size,
  mtime and ctime. That digest reaches no hash.

**Cleaning is manual.** The store grows across runs until you run
`heph tool gc`, which removes the stored assets no plugin of this workspace
resolves to and that were not used for 30 days, and the digests of `local`
files that no longer exist. An asset another process holds is skipped and
named, with its holder. A use refreshes an entry's last-use time only when it
is over a day old, so a warm run writes nothing. `heph tool resolve-plugins
--force` re-fetches every asset this workspace resolves (and nothing else).

`heph tool gc` also removes the old per-platform plugin cache,
`~/.heph/plugins/<os>-<arch>/`, which the store replaces. `HEPH_VERIFY_PLUGINS`
is no longer read: a stored asset was verified when it was built.

## Files a plugin ships

A plugin reaches its files in two ways, both by plugin path.

### As a target: `heph.plugin.file` and `//@heph/plugin`

Every plugin path is a target in the synthetic package `//@heph/plugin/<plugin>`,
in the `@heph/fs:file` form:

```
//@heph/plugin/node:file@path=src/scripts/build.sh
//@heph/plugin/node:file@path="src/scripts/my build.sh"
```

The path is an argument, never the target name; it is quoted when it needs to
be, and both spellings parse to the same address. Plugin code gets the address
from `heph.plugin.file(path)` (Starlark) or the SDK's `plugin_file(path)`
(native), and passes it as a `dep` or a `tool`:

```python
target(name = name, driver = "bash", deps = srcs,
       tools = [heph.plugin.file("src/scripts/build.sh")],
       run = "build.sh", out = "dist")
```

- The file is staged at a sandbox-relative path like any dep, so no store path
  reaches an argv, an env or an output. A file a subprocess needs always goes
  this way.
- **The key needs no download.** A `url` asset target's hashout covers where
  the file lands (plugin, asset, relpath) and the asset's store key, derived
  from the manifest, never from the url or the downloaded bytes. A consumer's
  key is computed without a download, a downstream cache hit downloads nothing,
  and the bytes are fetched only when a consumer is staged.
- **A file inside an archive is keyed by the whole archive.** Every release of
  `src` moves the key of every consumer of every `src/…` file, unchanged files
  included. Ship a file targets use often as its own file asset: its key then
  holds across releases as long as its bytes do.
- **Staging is checked.** The bytes come from the store entry the hashout
  names; a checksum mismatch fails the consumer, with no fallback; the relpath
  must be in the entry's file list, byte for byte, and name a regular file. A
  failed lazy fetch fails the consumer, the plugin stays loaded, and the next
  run retries.
- **A `local` asset target** works like `@heph/fs:file`: never cached, its
  content and exec bit re-hashed as it is read, so its consumers' keys follow
  edits.
- The asset target itself is never written to the heph cache: the store holds
  it.
- **Not listed.** `heph query //...` never enumerates `@heph/plugin`
  packages: listing an archive's files would need its download. An address
  resolves on its own.
- An unknown asset, an archive asset without a relpath, a relpath on a file
  asset, or a malformed path is refused at the `heph.plugin.file` call. A
  missing file inside an archive fails when the consumer is staged.

`heph.plugin` exists only inside a plugin module. In a BUILD file:
`heph.plugin is only defined inside a plugin module`.

### In process: `ctx.asset` (native plugins)

A native plugin reads an asset in its own process (a provider listing
packages, a driver at parse) through the SDK:

```rust
let tree = ctx.asset("templates").await?;   // fetched if lazy, at most once per engine
let text = tree.read("go/main.go.tmpl")?;  // checked against the recorded digest
let key = tree.digest_of("go")?;           // one digest over every file under go/
```

`ctx` is the `assets` of the `CreateCx` that `build` gets, for a component to
keep. `ctx.asset` returns a `PluginTree`:

| Method | Does |
| --- | --- |
| `open(relpath)` / `read(relpath)` | Streams or reads the file, checking its bytes against the recorded digest; a mismatch fails the read |
| `digest(relpath)` | `(relpath, sha256, executable)` |
| `digest_of(prefix)` | One digest over every file under a prefix, the path set included, for a component that lists a directory |
| `files()`, `is_file()`, `name()` | The file list (sorted by bytes), whether the asset is a file asset, its name |
| `root()` | The absolute path, **unverified**: reads through it are the plugin's responsibility |

A file asset is a one-file tree whose relpath is the asset name. For a stored
asset the digests come from the store's file list; for a `local` one the SDK
computes each on first request and keeps it for the process, so an edit
between parse and run fails the read instead of building under the old key.

`ctx.asset` is shared: concurrent callers share one download, a failed one is
not kept, and it answers a start-up asset with no fetch. Dropping the future
cancels it (`asset_cancellable(name, token)` stops on a token); a shared
download goes on while another caller waits on it.

What the engine cannot check, so the plugin owes it (the SDK's `files` module
docs say the same):

- A file a target's subprocess needs goes as a dep or a tool, by its
  `plugin_file` address, never as a path from a `PluginTree`.
- An asset read in process that shapes what a target produces is folded into
  that target's def hash: the digests of the files read, or the `digest_of` of
  a directory listed.
- A binary run from an asset goes through `crates/execrunner`, and its store
  path reaches no hash, no hashed argv and no output.
- No absolute path from `root()` reaches a hash or an output.

`plugin_file(path)` builds the address from the plugin's name, recorded at
create; an in-process (builtin) plugin uses `plugin_file_in(plugin, path)`.
Both check only the path grammar.

## Authoring a native plugin

A native plugin is a Rust library that depends on `plugin-sdk` and on no other
crate of heph's. The SDK has the traits, everything that their signatures name,
and the crates that an author needs beside them (`anyhow`, `async_trait`,
`serde_json`, `BoxFuture`).

### From an empty directory to a built target

You need [heph](../README.md#install), a stable Rust,
[devenv](https://devenv.sh), and a C compiler (on macOS the Command Line Tools).

**1. Get the SDK.** It isn't on crates.io, and a part of it is generated code
that is not in git. So a `git = "…"` dependency doesn't build: the SDK has to be
a path into a checkout of heph in which `gen` has run.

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

`Cargo.toml`, in place of that crate's own, which only works inside heph's
workspace:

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
  "host": { "name": "core.native", "requires": { "protocol": [1, 1] } },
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

`requires` and the keys of `entries` have to be what the library says of itself.
`heph tool probe-native target/debug/libhello.dylib` prints both:
`{"requires":{"protocol":[1,1]},"kinds":["providers","drivers","functions"]}`.
It loads the library, so a plugin that is not created without some option needs
`--options '{"name": "value"}'`. It refuses a library from before the protocol,
and `HEPH_PROTOCOL_*` changes nothing of what it prints.

```console
$ heph tool plugin check .
plugin hello 0.1.0 (/home/me/hello/plugin.json)
  code  target/debug/libhello.dylib  darwin/arm64 (this machine)  local (live)  also linux/amd64, linux/arm64
  runs on  core.native  requires {"protocol":[1,1]}
  status  ok, protocol 1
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

**5. Change it.** Set `GREETING` in `src/lib.rs` to `"good morning\n"`, run
`cargo build` in `hello`, and `heph run //app:hi --cat-out` in `example` again: it
prints `good morning`. Each run of heph loads the library anew, so there is
nothing to install or restart.

This driver's targets run each time, because a `TargetDef` isn't cached unless it
says so, with `def.cache = CacheConfig::on(true)` (of
`plugin_sdk::driver::targetdef`). From then on a target runs again only when its
key moves, and your code is in no key: put all that the output depends on in
`def.hash`, the plugin's `options:` among it, with a version that you raise when
the code writes something else. While you try things out, `heph run --force` runs
it anyway.

To publish it, point the manifest at release builds and run
`heph tool plugin pack .` (see [`pack`](#pack)). It needs the library of every
variant that the manifest names, so collect them first, or leave a platform out.

### When it goes wrong

**An error** that `run` returns fails the target with its text, and heph exits 1.
heph shows the text as you wrote it, so put no secret in it:

```
✗ //app:hi
  no greeting
```

**A panic** in a method that heph calls does the same. heph and its other targets
go on:

```
✗ //app:hi
  plugin `hello` panicked in driver `hello.greet` during run(//app:hi): lost it (HEPH_LOG=info,plugin_sdk::seam_panic=debug logs where it panicked)
```

With that `HEPH_LOG`, a line above it has `location=src/lib.rs:89:9`. No setting
prints a backtrace: use a debugger for that. Don't build with `panic = "abort"`:
a panic then ends heph.

**Logs.** Use `tracing`. The lines go to heph's own log, on stderr:
`tracing::info!("wrote it")` prints ` INFO wrote it plugin=hello`. `info` and
above is shown; `HEPH_LOG=info,hello=debug` adds your `debug!` lines. The name in
both is the crate's (with `_` for `-`), not the plugin's. Don't use `println!`: it
writes into heph's stdout, where `--cat-out` and `--json` write too.

**A debugger.** The library runs inside heph's process, so start heph under it, in
the workspace (`example`). A breakpoint in a library that isn't loaded yet is
`pending` until heph loads it. Name the file with your crate's directory, because
many crates have a `src/lib.rs`:

```console
$ rust-lldb -- heph run --no-tui --force //app:hi
(lldb) breakpoint set --file hello/src/lib.rs --line 87
(lldb) run
Process 72971 stopped
* thread #42, name = 'heph-plugin-worker', stop reason = breakpoint 1.1
```

**Tests.** Test your own functions with `cargo test`, as in any crate. For the
plugin as a whole, use `heph tool plugin check .` and `heph run` in a small
workspace such as `example`: they load the library as your users' heph does.
heph's crate `plugin-testkit` is for the plugins in heph's own tree. It makes
heph's types exhaustive, so code compiles under it that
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
the name that its own `config` says. That is the only place that names it: `greet`
is `<plugin>.greet` to a BUILD file, and an empty name is `<plugin>` itself, which
is what a provider usually has. A `config` that fails refuses the plugin.

#### Hooks

You can't write a hook yet. `Hook::on_event` takes a `BuildEvent`, which
`plugin_sdk` doesn't name; only a plugin in heph's own tree gets at it. A later
SDK can add the name without breaking a plugin.

For when it does: a hook gets the events that `proto/protocol/event.proto` has a
form for, and no others. Three kinds that a builtin hook sees have none in
protocol number 1. What a plugin's hook sees in their place:

| Not sent | What the hook sees |
| --- | --- |
| `RemoteCacheSkipped`: one target's lookup left out a remote cache, because of the credential that the cache needs | The target's `CacheOutcome`, without the reason. A cache that is off for the whole run is told, once, by `RemoteCacheDisabled` |
| `CredentialRefresh`: heph renewed a credential while a target ran, or failed to | Nothing of the renewal. If the run fails, its `TargetEnd` as for any other failure |
| `InvocationStart`: an entrypoint's program is about to start | Nothing that says so, `ExecuteStart` neither. What heph builds for it first is told as in any build |

### What can change in a later heph without breaking your plugin

A later `plugin_sdk` can add a field to a struct, a variant to an enum, a method
to a trait, and a name. Your code goes on compiling, because the compiler holds
you to three things now:

- Make a struct with its constructor, and set the rest with `with_…` or by
  assigning to the field: `TargetDef::new(addr).with_labels(labels)`. A literal
  (`TargetDef { … }`, also with `..Default::default()`) doesn't compile.
- Take a struct apart with a `..`.
- Give a `match` on an enum of heph's a `_` arm.
- A variant that has fields is like a struct: make it with its function
  (`CodegenMode::in_place(true)`), and match it with a `..`.

`crates/plugin-example/src/grows.rs` does each of these once.

A new trait method comes with a body, so your `impl` needs no change.

A few types stay as they are for ever, and can be matched in full: `Exit` and
`Disposition`, for example.

## Writing a host

A native plugin can provide hosts, so that others write plugins in a language or
a format that heph doesn't know. A host is an `Adapter`: heph hands it a guest,
which is a manifest and its files, and the adapter returns the guest's
components. They are the same functions, drivers and providers that a native
plugin has.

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
  "host": { "name": "core.native", "requires": { "protocol": [1, 1] } },
  "entries": { "hosts": "lib" },
  "assets": { "lib": [{ "local": "target/debug/libtext.dylib" }] }
}
```

The host's full name, which guests write, is `<plugin name>.<first argument of
AdapterInfo::new>`: `text.lines`. The third argument says what it takes as
`requires`; `heph tool plugin check` prints it after `accepts`.

A guest with the file `hello = Hello, world` gives BUILD files
`heph.greet.hello()`; its manifest is
[above](#a-plugin-on-another-plugins-host). While you write either,
`heph tool plugin check <name>` loads it with its host and says what is wrong.

**`requires` is your format.** heph asks `check_requires` before it downloads the
guest. A new release has to go on taking the `requires`, and the guests, that an
earlier one took.

**You see everything.** The host gets its guests' options, files and
credentials, secrets included. Keep guests apart: none may reach another one's
files, options or secrets through you. heph can't tell if one does.

**heph puts nothing of a host or of a guest's code into a key.** A driver whose
output depends on its own code, on its options or on its host's version has that
in its def hash, as every driver does, and a runner has it in its `fingerprint`.
`asset.tree()?.digest_of("")` hashes a file of the guest. A host whose version
can change results tells its guests its version.

**One library, many guests:**

- `start` runs once for each guest and each time heph loads the plugins, also at
  the same time. It may wait. A panic or an error in it fails that guest only.
- An error of a guest's function or driver reaches the user in its own words,
  after the guest's name and yours. heph adds no advice to it, so it has to say
  what to do.
- heph waits for nothing when a guest ends: what has to finish has to be part of
  a call.
- A program that is started inside `start` or a call of a guest's component ends
  with that guest. One from a thread or task of your own counts as the host's,
  and ends with the host.
- There is one log filter for the whole library, the one of the host's plugin.
- All versions of a guest share its `state_dir`, and so do all heph processes of
  the workspace. Name what you keep there, such as compiled code, by its content, the host's build, the platform
  and the settings.

`plugin_sdk::relay`, for a host that passes heph's protocol on to guests that
speak it, is unstable (feature `unstable-relay`): any release can change it.

## Authoring a Starlark plugin

A Starlark plugin is a module whose public top-level `def`s appear as
`heph.<plugin>.<fn>`. A call runs the def in the calling BUILD file's
evaluator, so its `target()` calls land in the caller's package exactly as a
hand-written macro's do, and its traceback runs from the BUILD file into the
plugin.

[`plugins/jq`](../plugins/jq/README.md) is a small one to start from: one
function, and another project's binary as a `url` asset. Every heph release
publishes it, as `heph-jq-plugin.json`.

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

declares `//web:web`, `//web:web_install` and `//web:web_test`.

### Exports

- The exports are the **public top-level `def`s of the `entries.functions`
  file**, found by parsing it, not evaluating it: the function set is known
  before any BUILD file is evaluated, so completion, `heph inspect functions`
  and the "did you mean" check see it.
- **A name that starts with an underscore is skipped**: make helpers private
  (`_name`) or move them to another module. Nothing but a plain top-level `def`
  is exported: not an alias (`app = _app`), a name brought in by `load()`, or a
  `def` under an `if`.
- Of two `def`s of one name the last counts, as in any Starlark file. A name
  that is assigned a value over its `def` (`app = 3`) fails when it is called.
- **Signature** comes from the annotations: `str`, `int`, `float`, `bool`,
  `None`, `list`, `list[T]`, `dict`, `dict[str, T]` and unions of them map to
  their types; `heph.types.*`, callables and unannotated parameters accept any
  value. Starlark checks the annotations at the call.
  **Doc** is the docstring.
- `heph.core.pkg()`, `glob()` and `file()` inside a def are the **calling**
  package's. A matrix cell carries through, so a plugin def works as a
  `heph.core.matrix` cell.

### Loads

`load()` inside a plugin resolves in the plugin's own namespace: `./` and
`../` relative to the module, `//` the plugin root (not the workspace root).
It never leaves the plugin's tree, and it reaches only the assets that the
plugin's entries on `buildfile.starlark` name: a load into a lazy asset, or into
one that only an entry on another host names, is refused at load. A workspace
file reaches a plugin only through `heph.<plugin>.<fn>`, never by `load()`.
Starlark plugins do not see each other.

### What is refused

- **At a plugin's top level**, every call that needs a package fails with
  "call this inside a def": `target()`, `provider_state()`, `glob()`, `file()`,
  any `heph.core.*` and any plugin function, also when one of the plugin's own
  defs makes the call. Pure builtins (`len`, `dict`, …), `heph.plugin.file` and
  a def that only computes a value are allowed. So a frozen plugin module
  depends only on its files.
- **`heph.core.num_cpu` and `heph.core.resource`** do not exist in a plugin,
  not even inside a def: they return host numbers, and a paved road writing
  one into a command would give every machine different keys.
- **No file reads.** A plugin has no file-read API; it declares targets that
  read files.
- **Called from another plugin** (through `FunctionCaller`): `heph.node.app:
  starlark function; callable from BUILD files only`.

### Diagnostics

A plugin's modules are evaluated once per engine, at the first call of one of
its functions; a run that calls none evaluates none. A failed evaluation is
not kept (the next run retries) and is reported once per run, naming the
plugin's file, never the install path:

```
plugin "node" 0.3.1 failed to evaluate at @node/src/functions.star:12: <error> (this is the plugin, not your BUILD file)
```

Frames inside a plugin print as `@<plugin>/<plugin path>:<line>`; a target a
plugin def declares is sited at the user's call. `heph validate` evaluates
every Starlark plugin and reports a broken one once, under the check
`plugin` (`problems[].check` in `--json`).

An evaluation that never ends (a plugin def that loops) runs until heph exits,
as a looping BUILD file does.

### Editor support

The BUILD-file LSP ([LSP.md](LSP.md#starlark-plugins)) completes and hovers
`heph.<plugin>.` from the registry, with each function's signature and
docstring. Go-to-definition on a plugin function opens its `def`. A document
that is one of a loaded plugin's modules is served as a plugin module: its
loads resolve inside the plugin, and completion offers the plugin's other
modules.

Inside a call to `heph.<plugin>.<fn>(…)`, signature help shows the
function's parameters with the one being typed highlighted, each documented
from the docstring's `Args:` section
([LSP.md](LSP.md#signature-help)).

A saved edit to a `local` plugin's files, or to `.hephconfig`, rebuilds the
LSP's engine before its next answer, so the new exports show without
restarting the server; if the plugin no longer loads, the server keeps the
previous engine and says so ([LSP.md](LSP.md#the-engine)). The exception: on
Linux, a native plugin rebuilt at the same path needs a restart of the server,
because a process there keeps the library it first loaded from a path.

A plugin's error is marked in the plugin's own file, on its line, open or
not; one with no place in a file is marked on the plugin's entry in
`.hephconfig`. A call in a BUILD file that fails inside a plugin is marked on
the call, naming the plugin, its file and its line
([LSP.md](LSP.md#a-plugins-errors)).

Current limits:

- A plugin module the entry's loads never reach is not recognized as a plugin
  module.

### The development loop

For a native plugin, see
[From an empty directory to a built target](#from-an-empty-directory-to-a-built-target).

1. Write `plugin.json` with `local` assets and point `.hephconfig` at it with
   `path:`. Nothing to package, no checksum; edits show on the next run.
2. Try it from an `example/` workspace with `heph query`, `heph validate` and
   `heph inspect functions`.
3. `heph tool plugin check .` checks the manifest as `pack` would and
   evaluates every module.
4. `heph tool plugin pack .` writes the release; try it through `path:` on the
   packed manifest, then upload.

## The CLI

| Command | Does |
| --- | --- |
| `heph tool plugin list` | Every registered plugin: its version, or `(builtin)`; where its `manifest` is; its `code`, the assets `entries` names, which are the plugin itself; what it says it is; a `runs on` line per host it runs on, with the plugin that provides it and its `requires`; each component under the name a BUILD file uses (and `(on <host>)` when the plugin runs on several); a `host` line per host it provides for other plugins; each `entries` key this heph skips, and each other `asset`. Of its code and of an asset it shows the file (its name alone when beside the manifest), the platform it is for, and whether it is downloaded. A `local` plugin shows `local (live)`. A native plugin has a `status` line with the protocol number it shares with this heph: `ok`, or `partial` when a feature is off between the two, with one `off` line per feature: why, what comes of it, and which side to upgrade. A plugin that this heph refuses has a `refused` line, and one that does not load for another reason (its manifest cannot be fetched or read, an option is wrong) a `failed` line that says why; the others are still listed, and the command exits 0. A plugin whose manifest was not read is listed under where that is. It fetches what loading the plugins needs, and never a lazy asset. |
| `heph tool plugin pack <dir>` | Publishes a development manifest (see below). |
| `heph tool plugin add <manifest-url>` | Fetches the manifest, never an asset; checks it against this heph (each host and its `requires`, the entries, a variant of every start-up asset for this platform); prints its name, version, description, each host with what runs on it, every plugin below it (these see its options and credentials) and each `entries` key this heph skips; says that installing a plugin trusts its author with code execution; and writes the `url:` entry with the manifest's checksum into `.hephconfig`, in the place of a release of that plugin that this heph refuses, or of its entry that has no checksum. It names the other entries that have none. A manifest it refuses writes nothing. For a manifest on this machine it writes nothing either, and shows the `path:` entry to add. |
| `heph tool plugin check <name\|dir\|manifest\|url>` | Says what the plugin's connection to this heph is like: its status, and each feature that is off, as `list` does. A plugin that this heph refuses exits 1. Also everything `pack` checks, except that a key this heph does not know is not refused: one in `entries` or in a `host` is listed as skipped, any other is ignored, as at load; and lists the platforms each asset covers. It fetches the start-up assets of a url manifest and nothing else (a `local` plugin needs no fetch), then evaluates every module of a Starlark plugin and reports the first error with its `@<name>/<relpath>:<line>`. |
| `heph tool resolve-plugins` | Loads every configured plugin, fetching its start-up assets; `--force` re-fetches them. |
| `heph tool gc` | Among the rest, removes unused store entries (see [The plugin store](#the-plugin-store)). |

`add` takes the manifest's url and no flags of its own. It prints
`plugin <name> <version>`, its description, one `runs on <host> <kinds>` line per
host, one `plugin <name> <version> (<manifest>) runs it and sees its options and
credentials` line per plugin below it, one `skipped "<key>"` line per `entries` key this heph does not know,
the trust statement, then `added to <config file>: url <url>, checksum
sha256:…`. It appends the entry at the end of the `plugins:` list, keeping
the rest of the file as written, and writes only if the file parses back with
exactly that entry added; otherwise it prints the entry to paste. A plugin of
that name already loaded is refused: remove its entry first to pin another
version. A `url:` entry whose plugin this heph refuses is replaced: it gets the
new url and checksum, and its `options:` and every comment stay (`replaced in
<config file>: …`). A profile overrides an entry by repeating its url, so the
entry is replaced in `.hephconfig` and in the file of each profile in
`HEPH_PROFILES`; `add` names any other profile that still has the old one. A
`path:` entry is never replaced. It has no `--json`: `heph tool plugin list --json` shows the plugin
once added.

`check` takes a plugin of `plugins:` by its name, a plugin directory, its
manifest, or a published manifest's url (fetched, at most 1 MiB). A bare name is
the configured plugin first, checked with its `options:`, and then a path:
write `./node` for the directory. A manifest that does not parse, or that `pack`
would refuse for more than an unknown key, is an error. Otherwise it loads the
plugin into an empty workspace and evaluates every module. The plugins whose
hosts it runs on are loaded too, as `plugins:` has them; without one of them the check fails, after
it has said what it can. For each host that the plugin provides, it prints the
kinds it runs, what it takes as `requires`, and, if it passes
heph's protocol on, which optional parts of it. It names each key in the
manifest's `host` that this heph skips. Text output has a `status` line for a
native plugin, with an `off` line for each feature that is off and a `not
implemented` line for each that a component does without; has the `code` and
`asset` lines of `list`, each with the other platforms the asset has a file for;
and ends with `loads`, or `loads, and every module evaluates` for a Starlark
plugin. `--json` prints one record `{name, version, manifest,
checksum, skipped_entries, assets: [{name, startup, platforms}], warnings,
error, status, refused, runs_on, description, skipped_host_keys, hosts}`:
`status` is `ok`, `partial`, `refused` or
`failed` (it did not load, for the reason in `error`); `refused`, `runs_on`,
`description` and `hosts` are those of `heph tool plugin list --json`;
`skipped_host_keys` holds the skipped keys as `{host, key}`;
`skipped_entries` holds the `entries` keys this heph does not know,
`checksum` is set for a url only, a platform is `linux/amd64` or `all`, and
`error` (`{at, module, missing_host, message}`, `null` on success) is also the command's
failure, so it exits non-zero after printing it.

`heph tool plugins` is removed, with no alias: use `heph tool plugin list`.
Its `--json` keeps the old keys with their meaning (`name`, `source`,
`provider`, `drivers`, `functions`, `runners`, `hooks`, `cache_backends`,
`presenters`, `sources`) and adds `version`, `description`,
`runs_on` (the hosts it runs on, `{name, plugin, version, requires, kinds}`,
sorted by name; `requires` is in its host's format, so read it by `name`),
`hosts` (each host it provides, `{name}`),
`skipped_entries` (the `entries` keys
this heph does not know, whose components are not loaded), `manifest`, `assets`
(`{name, startup, fetched, url, platform}`) and `local`. See
[JSON_OUTPUT.md](JSON_OUTPUT.md).

`heph inspect functions --json` shows, for each function, its `plugin`,
`name` and `signature`, the plugin's `version`, the `host` that runs its
`functions` entry, its `source` (`@node/src/functions.star:12`, for a
Starlark function) and `local`. A builtin's function has `version`, `host`
and `source` `null`. Rows are sorted by plugin, then name, and hold no path
on disk.

### `pack`

`heph tool plugin pack <dir>` reads the development manifest in `<dir>` (the
one file named `plugin.json` or `*-plugin.json`; a manifest file can be named
directly) and publishes every `local` asset under its own name:

- a directory as `tar+zstd` (or plain `tar`, on request), with every tree
  rule checked; a `local: "."` leaves out the manifest and `pack`'s own output
  directory;
- a file as `zstd`, `executable` taken from the file's mode.

zstd works hard here: a library of 27 MB becomes 6.4 MB in about 5 seconds. A
variant whose file is not there fails `pack`, which names the asset and the
platform.

It writes, into the output directory (by default `dist/` beside the
manifest):

| File | What |
| --- | --- |
| `<plugin>-<asset>.<ext>` | A platform-less asset |
| `<plugin>-<asset>_<os>_<arch>.<ext>` | One platform's variant |
| `<plugin>-plugin.json` | The published manifest: all-`url`, relative urls, encodings and checksums filled in, `manifest: 1`. `entries` are copied as written, but for a native host's `requires` (below) |
| `<plugin>-plugin.json.sha256` | The manifest's checksum, `sha256:<hex>`, the value `.hephconfig` pins |

A native plugin's development manifest can leave out the `requires` of
`core.native`: `pack` opens this platform's library, which runs code of it, and
writes [what the library requires](#what-a-library-requires) into the published
manifest.

- A `requires` that is written has to be the library's, or `pack` refuses it
  and says what the library requires.
- A library from before the protocol is refused, whatever is written: rebuild
  it.
- Where the library cannot be opened (no variant for this platform, or
  something it is linked with is missing), a `requires` that is written is
  published with a warning that it was not checked. Without one, or with one
  that heph does not read, `pack` fails and names the platforms to pack on.

A `path:` entry on the development manifest, and `check`, need no `requires`
either: heph reads it from this platform's library in the same way, which has
to be a `local` file. One that is written is held to the library as ever, and a
manifest from a `url:` always has it. `heph tool probe-native <library>` prints
it.

The extension follows the encoding: `zstd` → `.zst`, `tar+zstd` →
`.tar.zst`, `tar` → `.tar`. The `<plugin>-` prefix lets one GitHub release hold
several plugins. `pack` prints every file it wrote and "upload these together
with the manifest".

- With a base url, `pack` writes absolute urls, for assets hosted elsewhere.
- A variant with an absolute `https` url is copied into the published manifest
  as written, and not fetched. That is how a plugin uses another project's
  released file (protoc) without publishing a copy. `pack` refuses a relative
  or plain `http` url, and a url for a native plugin's library, which it has to
  open.
- `pack` refuses a key it does not know, in `entries` or anywhere else, an asset whose variants mix files and directories, any `os`,
  `arch` or `encoding` outside the known lists, and two outputs with one file
  name: `pack: assets b and b_linux_amd64 both write p-b_linux_amd64.zst; rename one`.
- It checks the published manifest by parsing it back before writing
  anything, so it never writes a manifest the loader would refuse.
- To publish a copy of a third-party file instead, name it with `local`.

Flags:

| Flag | Does |
| --- | --- |
| `--out <dir>` | Where the files go; default `dist/` beside the manifest |
| `--encoding tar+zstd\|tar` | How a directory asset is written (default `tar+zstd`); a file is always `zstd` |
| `--version <version>` | Publish this version, not the one in the development manifest, which stays as it is |
| `--base-url <url>` | Write absolute urls `<url>/<file>` instead of relative ones |
| `--json` | One record `{name, version, manifest, checksum, files, warnings}`: `manifest` is the published manifest's path under `--out`, `checksum` its `sha256:<hex>`, and each of `files` is `{path, kind, asset, platform, encoding, checksum}` with `kind` `asset`, `manifest` or `checksum` |

Warnings go to stderr: a plain `http` url, and a `requires` for another plugin's
host. `pack` reads no workspace, so it can't ask that host; `check` does.

### Native plugin releases

A cdylib's release manifest is written by `tools/pluginmanifest`, never by
hand. It runs neither heph nor the plugin: it reads what the library is built
from. The plugin's crate has a `heph-plugin.json` beside its `Cargo.toml`:

| Key | What it says |
|---|---|
| `kinds` | The component kinds that the plugin creates. They become the `entries`, each naming `lib`. |
| `min_protocol` | The lowest protocol number that the plugin works with. Left out, it is 1. |
| `needs` | The names of what the crate has in `PluginDef::needs`. |

The highest protocol number is the last one in
`crates/plugin-abi/protocol/ledger.txt`. A test in each crate,
`plugin_testkit::release_manifest`, runs the tool and compares the manifest with
what the plugin says of itself and what it creates, so neither can drift from
the library; `tests/root/ci_gate.rs` fails for a released plugin without that
test.

The tool (`go run .` inside `tools/pluginmanifest`; its header comment has full
examples) takes the crate as `-crate` and has two modes:

- `-from-dir <dir> -prefix <prefix>` writes a release manifest: each
  `<prefix>_<os>_<arch>.{so,dylib}` in the directory is a `lib` variant with a
  relative url, its `.zst` beside it used (`encoding: zstd`) when present.
- `-local <library>` writes a development manifest with one `local` variant
  for this machine, used in place (what the devenv `install-<name>-plugin`
  scripts install under `~/.heph/plugins/<name>/`, for a `path:` entry).

It writes the manifest's checksum to `<out>.sha256` and to stderr.
`scripts/install-release-plugins.py` downloads this platform's variant beside
the installed manifest, so a `path:` install resolves its relative urls on
disk.

A new major version of the SDK may change its source surface: an author who
chooses to upgrade may have to edit code. No plugin that is already built is
affected (see [PLUGIN_PROTOCOL.md](PLUGIN_PROTOCOL.md)).

## Trust and hermeticity

- **Installing any plugin trusts its author with code execution.** A Starlark
  plugin is not a safer tier: it does no I/O at evaluation, but it declares
  targets that run arbitrary commands in every package that calls it. `add`
  says so as it installs.
- **The pin chain.** `.hephconfig`'s checksum pins the manifest; the manifest
  pins each asset's checksum, its hosts and its entries. An asset fetched by
  url is used only if its bytes match, checked before decoding, for every
  host.
- **`local` assets** appear only in a `path:` manifest and stay inside its
  directory.
- **Nothing about a plugin reaches a def hash by itself.** Not its version, its
  host, an asset's store key, its url or its path. A function's output is hashed
  as the targets it declares, so a plugin release that changes no declared
  target and no asset its targets use changes no key. A driver puts what its
  outputs depend on into its def hash. A `//@heph/plugin` asset target's hashout
  is in its consumers' keys, as any dep's is.
- **A host answers for its guests.** It sees all that they get, and heph can't
  check that it keeps them apart.
- **No absolute path** reaches a Starlark value, a declaration or a Starlark
  error: modules are named `@<plugin>/<path>`. A native plugin holds absolute
  paths, so keeping them out of hashes and outputs is its duty (see
  [`ctx.asset`](#in-process-ctxasset-native-plugins)).
- **A `local` native plugin's code is in no key**, as before; hence the
  remote-cache rule above.

## Coming from an older heph

heph refuses every plugin built before its plugin protocol. A command that
loads the plugins fails and names each of them:

```
plugin "go" 0.9.0 (manifest <src>) was built before heph's plugin protocol. Replace its entry in .hephconfig: heph tool plugin add <url of a release made for this heph>
```

Run that command once per plugin, with the url of the new release's
`<plugin>-plugin.json`. It changes the entry's url and checksum in each file
the message names and nothing else, so `options:` stay. The order does not
matter: `add` works while other plugins are still refused.

- `heph tool plugin list` works too, and shows which plugins are left.
- A profile (`ci.hephconfig`) with an entry of its own for the plugin has to
  be in `HEPH_PROFILES` to be changed. `add` says so if it finds one that is
  not: run the same command again with `HEPH_PROFILES=ci`.
- A plugin with a `path:` entry is built here: rebuild or repack it.
- `heph tool gc` and `heph tool resolve-plugins` fail with the same message
  until every plugin is replaced, and remove nothing.

## Migrating from the old manifest

The manifest format is new and breaking. A manifest released in the old one
(no `manifest` field, and `artifacts`) is from before the protocol, as is one
whose `core.native` `requires` is a version string. For a plugin's author:

- A `url:` entry without `checksum:` is refused.
- A cdylib must be rebuilt with an SDK that has the
  [plugin protocol](PLUGIN_PROTOCOL.md) and its manifest regenerated with
  `tools/pluginmanifest`.
- The old `compressed` alternates are gone: each variant has one `encoding`.
- `heph tool plugins` is now `heph tool plugin list`.
- `HEPH_VERIFY_PLUGINS` does nothing.
- The old cache under `~/.heph/plugins/<os>-<arch>/` is unused; `heph tool gc`
  removes it.

A manifest of a newer format is refused with "this heph reads up to 1;
upgrade heph". A later kind of component is a new `entries` key, which an
older heph skips; a later field or meaning is a new `manifest` number, and
`pack` and `tools/pluginmanifest` write the lowest number that expresses the
manifest, so no publisher cuts off older hephs by accident.
