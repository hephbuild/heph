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
  takes it with one call.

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
| The SDK side (`plugin_file`, `PluginTree`) | `crates/plugin-sdk/src/files.rs`, `crates/plugin-sdk/src/ctx.rs` |
| A cdylib's release manifest | `tools/pluginmanifest` |

How a function is written, called and kept pure is in
[PLUGIN_FUNCTIONS.md](PLUGIN_FUNCTIONS.md); this doc is about what a plugin
is, how it is published and installed, and the files it ships.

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
  "host": { "name": "core.native", "requires": "0.28.0" },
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
| `host` | The plugin's default host, `{ "name", "requires" }` | Runs every entry written as a plain path. Required when an entry is a plain path; refused when no entry uses it (unless an entry is skipped, which may be the one). |
| `entries` | Which plugin path serves each component kind, and on which host: `providers`, `drivers`, `functions`, `hooks`, `runners`, `presenters` and `sources` (credentials, see [CREDENTIALS.md](CREDENTIALS.md)), `cache_backends` (remote cache backends) | At least one. A key this heph does not know is skipped (below). A plain path runs on the default `host`; an object `{ "host": {…}, "path": "…" }` runs on its own host. |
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
says nothing of it. `pack` refuses it by its path, and publishes nothing:
`key "assets.src[0].encodng" is not known to this heph, which ignores it at
load; correct or remove it, or use a heph that knows it`.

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
| `core.native` | The engine | The plugin's ABI version, a string such as `"0.28.0"`, checked with the same rule as the library's own ABI symbol, which still has the final say at `dlopen` | Every kind |
| `buildfile.starlark` | The builtin `buildfile` plugin | An integer API level, today `1`. A level-N host runs every plugin of level N or lower unchanged | `functions` |

Every entry a plugin runs on `core.native` names the same file: one library
is one plugin. The library's other assets are data it reaches as
`//@heph/plugin` targets or through `ctx.asset` (see
[Files a plugin ships](#files-a-plugin-ships)).

### One plugin on several hosts

An entry can name its own host, so one plugin can ship a native driver and the
Starlark functions that declare targets on it:

```json
{
  "manifest": 1,
  "name": "proto",
  "version": "1.2.0",
  "host": { "name": "core.native", "requires": "0.28.0" },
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
| `url:` | A published manifest. Needs `checksum:`, the sha256 of the manifest's bytes: `plugins entry <url> has no checksum; run heph tool plugin add <url>, or copy the checksum from the release's .sha256 file`. The checksum pins the manifest, and through it every asset's checksum, the hosts and the entries. |
| `checksum:` | `sha256:<hex>`; only on a `url:` entry. |
| `path:` | A manifest on disk, read on every run. `~/` is expanded and a relative path is joined to the workspace root, not the cwd. The only kind of entry whose manifest may have `local` assets. |
| `options:` | The plugin's options, handed to every host the plugin uses. |
| `remote_cache_writes: true` | Only on a `path:` entry; see below. |

A `host:` key is refused: the manifest names the host of each entry.

Plugins register in `.hephconfig` order, whatever their hosts: always-on
builtins, then `builtin:` entries, then `path:`/`url:` entries in the order
written.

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

A `local` asset's code is in no cache key. So while a plugin provides
**drivers or runners** from a `local` asset, heph refuses remote-cache
**writes** for the run (reads are kept), and says why once:

```
remote cache writes are off: plugin "proto" provides drivers or runners from a local asset, which no cache key covers; set remote_cache_writes: true on its plugins entry to keep them
```

Without this, a development driver's outputs would be pushed under the keys
of the released one. A plugin whose `local` entries are functions only does
not turn writes off: its functions are hashed as the targets they declare.
The opt-in is per plugin, so trusting one local plugin does not open the cache
to another:

```yaml
plugins:
  - path: ../heph-proto/plugin.json
    remote_cache_writes: true
```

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

`PluginCtx::new(functions)` in `heph_plugin_create` gives `ctx`. `ctx.asset`
returns a `PluginTree`:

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

## Authoring a Starlark plugin

A Starlark plugin is a module whose public top-level `def`s appear as
`heph.<plugin>.<fn>`. A call runs the def in the calling BUILD file's
evaluator, so its `target()` calls land in the caller's package exactly as a
hand-written macro's do, and its traceback runs from the BUILD file into the
plugin.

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
It never leaves the plugin's tree, and it reaches start-up assets only: a load
into a lazy asset is refused at load. A workspace file reaches a plugin only
through `heph.<plugin>.<fn>`, never by `load()`. Starlark plugins do not see
each other.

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
| `heph tool plugin list` | Every registered plugin: its version, or `(builtin)`; where its `manifest` is; its `code`, the assets `entries` names, which are the plugin itself; a `runs on` line per host it runs on with its `requires`, each component under the name a BUILD file uses (and `(on <host>)` when the plugin runs on several), a host it provides for other plugins included (`host`, as `buildfile` provides `buildfile.starlark`), each `entries` key this heph skips, and each other `asset`. Of its code and of an asset it shows the file (its name alone when beside the manifest), the platform it is for, and whether it is downloaded. A `local` plugin shows `local (live)`. Never fetches. |
| `heph tool plugin pack <dir>` | Publishes a development manifest (see below). |
| `heph tool plugin add <manifest-url>` | Fetches the manifest, never an asset; checks it against this heph (each host and its `requires`, the entries, a variant of every start-up asset for this platform); prints its name, version, each host with what runs on it and each `entries` key this heph skips; says that installing a plugin trusts its author with code execution; and writes the `url:` entry with the manifest's checksum into `.hephconfig`. A manifest it refuses writes nothing. |
| `heph tool plugin check <dir\|manifest\|url>` | Everything `pack` checks, except that a key this heph does not know is not refused: one in `entries` is listed as skipped, any other is ignored, as at load; and lists the platforms each asset covers. It fetches the start-up assets of a url manifest and nothing else (a `local` plugin needs no fetch), then evaluates every module of a Starlark plugin and reports the first error with its `@<name>/<relpath>:<line>`. |
| `heph tool resolve-plugins` | Loads every configured plugin, fetching its start-up assets; `--force` re-fetches them. |
| `heph tool gc` | Among the rest, removes unused store entries (see [The plugin store](#the-plugin-store)). |

`add` takes the manifest's url and no flags of its own. It prints
`plugin <name> <version>`, one `runs on <host> <kinds>` line per host,
one `skipped "<key>"` line per `entries` key this heph does not know,
the trust statement, then `added to <config file>: url <url>, checksum
sha256:…`. It appends the entry at the end of the `plugins:` list, keeping
the rest of the file as written, and writes only if the file parses back with
exactly that entry added; otherwise it prints the entry to paste. A plugin of
that name already loaded is refused: remove its entry first to pin another
version. It has no `--json`: `heph tool plugin list --json` shows the plugin
once added.

`check` takes a plugin directory, its manifest, or a published manifest's
url (fetched, at most 1 MiB). A manifest that does not parse, or that `pack`
would refuse for more than an unknown key, is an error. Otherwise it loads the plugin into an empty
workspace and evaluates every module; text output lists each asset as
`asset <name> start-up|lazy <platforms>` and ends with `loads, and every
module evaluates`. `--json` prints one record `{name, version, manifest,
checksum, skipped_entries, assets: [{name, startup, platforms}], warnings,
error}`: `skipped_entries` holds the `entries` keys this heph does not know,
`checksum` is set for a url only, a platform is `linux/amd64` or `all`, and
`error` (`{at, module, message}`, `null` on success) is also the command's
failure, so it exits non-zero after printing it.

`heph tool plugins` is removed, with no alias: use `heph tool plugin list`.
Its `--json` keeps the old keys with their meaning (`name`, `source`,
`provider`, `drivers`, `functions`, `runners`, `hooks`, `cache_backends`,
`presenters`, `sources`) and adds `version`,
`runs_on` (the hosts it runs on, `{name, requires, kinds}`, sorted by name;
`requires` is in its host's format, so read it by `name`), `hosts` (the full
name of each host it provides), `skipped_entries` (the `entries` keys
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

It writes, into the output directory (by default `dist/` beside the
manifest):

| File | What |
| --- | --- |
| `<plugin>-<asset>.<ext>` | A platform-less asset |
| `<plugin>-<asset>_<os>_<arch>.<ext>` | One platform's variant |
| `<plugin>-plugin.json` | The published manifest: all-`url`, relative urls, encodings and checksums filled in, `manifest: 1`. `entries` are copied as written |
| `<plugin>-plugin.json.sha256` | The manifest's checksum, `sha256:<hex>`, the value `.hephconfig` pins |

The extension follows the encoding: `zstd` → `.zst`, `tar+zstd` →
`.tar.zst`, `tar` → `.tar`. The `<plugin>-` prefix lets one GitHub release hold
several plugins. `pack` prints every file it wrote and "upload these together
with the manifest".

- With a base url, `pack` writes absolute urls, for assets hosted elsewhere.
- A variant with an absolute `https` url is copied into the published manifest
  as written, and not fetched. That is how a plugin uses another project's
  released file (protoc) without publishing a copy. `pack` refuses a relative
  or plain `http` url.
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
| `--base-url <url>` | Write absolute urls `<url>/<file>` instead of relative ones |
| `--json` | One record `{name, version, manifest, checksum, files, warnings}`: `manifest` is the published manifest's path under `--out`, `checksum` its `sha256:<hex>`, and each of `files` is `{path, kind, asset, platform, encoding, checksum}` with `kind` `asset`, `manifest` or `checksum` |

Warnings (a plain `http` url) go to stderr.

### Native plugin releases

A cdylib's release manifest is written by `tools/pluginmanifest`, never by
hand. It reads what the manifest promises from the built library: the hidden
`heph tool probe-native <library>` loads the library through `core.native` and
prints `{"abi": "x.y.z", "kinds": [...]}`, which become the host's `requires`
and the `entries` (each naming `lib`), so neither can drift from the library.
Its `--options` (the tool's `-options`) passes an `options:` map for a library
whose create needs one. The tool (`go run .` inside `tools/pluginmanifest`;
its header comment has full examples) has two modes:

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
- **Nothing about a plugin reaches a def hash by itself.** Not its version,
  an asset's store key, its url or its path. A function's output is hashed as
  the targets it declares, so a plugin release that changes no declared target
  and no asset its targets use changes no key. The one plugin-derived identity
  is a `//@heph/plugin` asset target's hashout, which its consumers fold in as
  any dep's.
- **No absolute path** reaches a Starlark value, a declaration or a Starlark
  error: modules are named `@<plugin>/<path>`. A native plugin holds absolute
  paths, so keeping them out of hashes and outputs is its duty (see
  [`ctx.asset`](#in-process-ctxasset-native-plugins)).
- **A `local` native plugin's code is in no key**, as before; hence the
  remote-cache rule above.

## Migrating from the old manifest

The manifest format is new and breaking. A manifest without a `manifest`
field is refused:

```
plugin manifest <src>: no format version: it was published for an older heph; use a release of the plugin made for this one
```

- Use a release of each plugin published for this heph, and reinstall it with
  `heph tool plugin add <manifest-url>`, which writes the new checksum. A
  `url:` entry without `checksum:` is refused.
- A cdylib must be rebuilt against this heph's plugin ABI (0.28.0) and its
  manifest regenerated with `tools/pluginmanifest`.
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
