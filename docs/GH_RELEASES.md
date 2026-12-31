# GitHub release assets

`heph.gh.release_asset(...)` makes a GitHub release asset a target, and can
unpack it. It is a function of the `gh` plugin (`crates/plugin-gh`, shipped as
the `plugin-gh-cdylib` cdylib), so the plugin must be enabled in `.hephconfig`.

```python
gh = heph.gh.release_asset(
    name = "gh",
    repo = "cli/cli",
    tag = "v2.40.0",
    asset = "gh_2.40.0_linux_amd64.tar.gz",
    sha256 = "…",
    extract = True,
    strip_components = 1,
)
# gh == "//third_party/gh:gh", a directory holding bin/gh, share/…
```

| Argument | Default | Meaning |
|---|---|---|
| `name` | required | The target name. The function returns `//<pkg>:<name>`. |
| `repo` | required | `owner/name`, letters, digits, `.`, `_`, `-`. |
| `tag` | required | The release tag. May contain `/`. |
| `asset` | required | The asset's file name. |
| `sha256` | none | Forwarded to `http_fetch`. Without it the fetch is unverified and `http_fetch` warns. |
| `extract` | `False` | Unpack the asset. |
| `format` | inferred | With `extract` only: the archive format. One of `tar`, `tar.gz` (`.tgz`), `tar.xz` (`.txz`), `tar.zst` (`.tzst`), `zip`, or `gz` (`.gz`: one gzipped file, not a tar). Inferred from `asset`'s suffix, case-insensitively. The longest suffix wins: `x.tar.gz` is a `tar.gz`, `x.gz` a `gz`. An unknown suffix needs `format =`. |
| `strip_components` | `0` | With `extract` only: the number of leading path components to drop, as `tar --strip-components`. Usually `1` for a GitHub tarball, which holds one top-level directory. Refused with a `gz` asset, which is one file. |
| `include` | every entry | With `extract` only: glob patterns, a string or a list, in the syntax of `relocate`'s `include`. They are matched against each unpacked path after `strip_components` (`bin/tool`). Only the files and links that match a pattern are extracted, and each pattern must match one. See [Picking the binary](#picking-the-binary). |
| `support_files` | none | With `extract` only, and only with `include`: glob patterns of files that are extracted and staged with the output, but are not part of it. Each pattern must match a file, and no file may match both options. See [`ARCHIVE.md`](ARCHIVE.md). |
| `max_bytes` | 4 GiB | With `extract` only: the most bytes that the archive's entries may decode to. In a tar, an entry that `include` leaves out counts too, because heph reads past it. |
| `max_entries` | 1,000,000 | With `extract` only: the most entries the archive may hold. |
| `executable` | `False` | `True` marks the fetched file executable, or with `extract` every unpacked file, for any format. A `gz` records no mode, and neither does a zip built on Windows. With `extract` only, glob patterns (a string or a list, `include`'s syntax) mark only the unpacked files that match one. The bit is only ever added. |
| `out` | see below | Without `extract`: the fetched file's name (default `asset`). With it: the output directory (default `name`). See [`out`](#out). |
| `credentials` | none | Credential targets (`docs/CREDENTIALS.md`) for a private repository. The asset is then fetched through the API. See [Private repositories](#private-repositories). |
| `server_url` | `https://github.com` | The GitHub server the release is on. See [`server_url` and `api_url`](#server_url-and-api_url). |
| `api_url` | derived from `server_url` | The server's REST API, where a private asset is looked up and fetched. |
| `cache` | local and remote; the release JSON local only | Caching for the asset (fetched, and unpacked with `extract`) and, with `credentials`, the release JSON. It has the shape of every driver's `cache`. `False` turns off both tiers. `{"remote": False}` keeps the targets local-only. `{"max_age_local": "24h"}` makes an older local entry a miss and turns the remote off (see [CREDENTIALS.md](CREDENTIALS.md#live-state-cachemax_age_local)). The release JSON takes the `enabled` and `history` of this value, so `False` turns it off too. It stays local-only unless this is a dict that says `"remote": True`. See [Private repositories](#private-repositories). |

## What it declares

The function does no HTTP itself. It declares targets in the calling package,
exactly as if the BUILD file had written them, and the engine builds them:

- `extract = False`: one `http_fetch` target named `name`.
- `extract = True`: two targets.
  - An `http_fetch` named `<name>_archive`. Its output is the archive, named
    `asset`.
  - An `archive.extract` named `name`, whose `src` is that `http_fetch`.

Some calls need a heph that is new enough:

- **`extract = True`** needs a heph that ships the builtin `archive` plugin.
  `archive.extract` is a driver of that plugin ([ARCHIVE.md](ARCHIVE.md)), and
  the gh cdylib does not contain it. With an older heph the target fails with
  "unknown driver `archive.extract`".
- **`credentials`** needs a heph whose `http_fetch` knows the `unpinned` option,
  which `<name>_release` sets. It also needs the `refresh` option, which the
  asset fetch sets. An older heph refuses the unknown key when it parses the
  target. It never builds a different target without an error.
- **`support_files`** needs a heph whose `archive.extract` knows it. An older
  heph refuses a call that uses it, at parse, as an unknown key. The function
  forwards the option only when it is set, so every other call works there.

`<name>_archive` is reserved in the calling package. With `credentials`,
`<name>_release` and `<name>_url` are reserved too. Do not use these names for
your own targets, because nothing refuses them. A package that holds two
targets of one name answers with the first, so the other is never used, and
heph reports nothing.

To see what a call declared:

```sh
heph query -e '//third_party/gh'                   # every target in the package
heph inspect spec //third_party/gh:gh_archive      # one target's driver and config
```

The URL is `{server_url}/{repo}/releases/download/{tag}/{asset}`. Each
`/`-separated segment of the tag is percent-encoded, and the `/`s stay, as in
GitHub's own download URLs. The asset is one encoded segment. `http_fetch`
takes the URL as written.

`http_fetch` does the fetching, verification and caching (see its driver docs).
The cache key of the extracted tree comes from the archive's content through
the dep, plus `format`, `strip_components`, `include`, `support_files`,
`executable` and `out`.

## `out`

Without `extract`, `out` names the fetched file. With `extract`, it names the
directory that the archive unpacks into. Both are relative to the package:

```python
heph.gh.release_asset(name = "jq", repo = "jqlang/jq", tag = "jq-1.7.1",
                      asset = "jq-linux-amd64", executable = True)
# //p:jq is the file p/jq-linux-amd64; with out = "jq", the file p/jq

heph.gh.release_asset(name = "gh", repo = "cli/cli", tag = "v2.40.0",
                      asset = "gh_2.40.0_linux_amd64.tar.gz",
                      extract = True, strip_components = 1)
# //p:gh is the directory p/gh/ (bin/gh, share/…); with out = "tools/gh",
# the directory p/tools/gh/

heph.gh.release_asset(name = "ra", repo = "rust-lang/rust-analyzer", tag = "2025-01-06",
                      asset = "rust-analyzer-x86_64-unknown-linux-gnu.gz",
                      extract = True, executable = True)
# //p:ra is the directory p/ra/ holding one executable file,
# rust-analyzer-x86_64-unknown-linux-gnu: a tool as it is
```

With `extract`, `out` must not be `asset`, because the archive is already that
file.

## Picking the binary

A tool is one file, so an extracted directory is a tool only when it holds
exactly one file. Most release archives ship a binary next to a README or a
license. Extract only the binary with `include`, and use the result in `tools`:

```python
heph.gh.release_asset(name = "gh", repo = "cli/cli", tag = "v2.40.0",
                      asset = "gh_2.40.0_linux_amd64.tar.gz",
                      extract = True, strip_components = 1,
                      include = "bin/gh")
# //p:gh is the directory p/gh/ holding only bin/gh

# tool-linux.zip holds `tool` and `README.md`, built on Windows: no
# entry records a Unix mode, so `executable = True` makes `tool` runnable.
heph.gh.release_asset(name = "tool", repo = "acme/tool", tag = "v1.0",
                      asset = "tool-linux.zip", sha256 = "<sha256>",
                      extract = True, include = "tool", executable = True)

target(name = "use", driver = "bash", run = "tool --version > $OUT",
       out = "version.txt", tools = [":tool"])
```

`include` matches each path below the output, after `strip_components`
(`bin/gh`, not `gh_2.40.0_linux_amd64/bin/gh`). A pattern that matches
nothing fails the extract, and the error lists the paths it was matched against
([ARCHIVE.md](ARCHIVE.md#unpacking-rules) has the rules). `executable` takes
the same patterns, to mark some files only (`executable = ["bin/*"]`). If
`include` keeps a symlink, it must also keep what the symlink points at.

wax, a glob library, matches the patterns ([ARCHIVE.md](ARCHIVE.md#patterns)):

- Patterns are case-sensitive: `bin/*` does not match `Bin/gh`.
- `*` matches dotfiles: `bin/*` matches `bin/.hidden`.
- `**/gh` also matches a top-level `gh`.
- Names are compared byte for byte. A zip made on macOS may store an accented
  name decomposed (NFD). A pattern typed precomposed (NFC) does not match it.
  Write the pattern in NFD, or use a `*` there.

A pattern that no path can match (`"/bin/gh"`, `"./bin/gh"`, `"bin/"`,
`"bin//gh"`) is refused when the extract is parsed. The error gives the fix
(for `"bin/"`, write `"bin/**"`).

Some binaries need files from their release beside them. Name those files in
`support_files`. They are extracted and staged with the binary, but are never
on `PATH`, so the binary stays a one-file tool
([ARCHIVE.md](ARCHIVE.md#archiveextract)):

```python
heph.gh.release_asset(name = "protoc", repo = "protocolbuffers/protobuf",
                      tag = "v29.3", asset = "protoc-29.3-linux-x86_64.zip",
                      extract = True, include = "bin/protoc",
                      support_files = "include/**", executable = ["bin/protoc"])
# //p:protoc outputs p/protoc/bin/protoc; p/protoc/include/… rides with it
# as support files, at $HEPH_TOOLS_DIR/p/protoc/include in a tool user:
# pass it as `protoc -I "$HEPH_TOOLS_DIR/p/protoc/include" …`
```

To pick a file out of a target that is not an extract, use a `relocate`
([RELOCATE.md](RELOCATE.md)). Its `include` matches the dep's paths from the
workspace root, `<package>/<out>/…` (`p/gh/bin/gh`). `heph inspect outputs
//p:gh` lists them. heph checks that a tool is one file when the consumer runs,
not at `heph query` or `heph validate`.

## Pinning: `sha256`

`sha256` is the hash of the asset. With `extract` that is the archive, never
the unpacked tree. There are three ways to get it:

- Most releases publish a checksums asset (`checksums.txt`, `*.sha256`). Copy
  the asset's line from it.
- Download the asset once and hash it:
  `sha256sum gh_2.40.0_linux_amd64.tar.gz`.
- Build without `sha256`. `http_fetch` warns that the fetch is unverified and
  prints the hash of what it fetched. Check that hash against the release
  before you use it.

A wrong `sha256` fails the fetch with `checksum mismatch … expected …, got …`.

## Per-platform assets

A release ships one asset per platform, each with its own `sha256`. Declare one
`release_asset` per platform with `heph.core.matrix` (see `docs/MATRIX.md`).
Each cell names its own target and returns what `release_asset` returns,
`//<pkg>:<name>`:

```python
ASSETS = {
    "linux/amd64":  ("tool-1.2.0-x86_64-unknown-linux-gnu.tar.gz",  "<sha256>"),
    "linux/arm64":  ("tool-1.2.0-aarch64-unknown-linux-gnu.tar.gz", "<sha256>"),
    "darwin/arm64": ("tool-1.2.0-aarch64-apple-darwin.tar.gz",      "<sha256>"),
}

def _tool(platform):
    asset, sha = ASSETS[platform]
    return heph.gh.release_asset(
        name = "tool." + platform.replace("/", "-"),
        repo = "acme/tool",
        tag = "v1.2.0",
        asset = asset,
        sha256 = sha,
        extract = True,
        strip_components = 1,
    )

TOOL = heph.core.matrix(
    axes = {"platform": ["linux/amd64", "linux/arm64", "darwin/arm64"]},
    cell = _tool,
    default = {"platform": heph.core.os() + "/" + heph.core.arch()},
)
```

`TOOL.cells` is a list with one entry per platform, in axis order:

- `[c.value for c in TOOL.cells]` is every platform's tool
  (`//p:tool.linux-amd64`, ...). So a darwin laptop can bundle the
  `linux/arm64` one.
- `c.axes["platform"]` says which platform an entry is for.
- Every cell is an ordinary target.

`TOOL.default` is this machine's tool (`tools = [TOOL.default]`). On a machine
with no cell, the `heph.core.matrix()` call fails with a message that lists the
cells. Leave `default` out to evaluate the file on any machine. A consumer of
`TOOL.default` gets this machine's tool, so its cache key differs wherever the
tool's files differ.

The asset name is not templated. A `${param:goos}` in an `http_fetch` url
takes one `sha256` for every platform, so it cannot pin a per-platform asset.

## Troubleshooting

- A 404 on the asset fetch has two possible causes:
  - The `repo`, `tag` or `asset` does not exist. `heph inspect spec` shows the
    URL built from them.
  - The repository is private and needs `credentials`. See
    [below](#troubleshooting-private-assets).
- `checksum mismatch`: the asset changed, or `sha256` is that of another
  platform.
- `nothing to extract: strip_components = N removed every entry`: the error
  lists the first entries. Count their leading directories and lower
  `strip_components`.
- `` `include` pattern "…" matches no file or link in the archive ``: the
  error lists the first unpacked paths, after `strip_components`. Match one
  of those.
- `` `executable` as glob patterns applies only with `extract = True` ``:
  without `extract` the asset is one file. Use `executable = True`.
- `raise max_bytes` / `raise max_entries`: the archive is larger than the
  bound. Set the argument if the archive is meant to be that large.

## `server_url` and `api_url`

Both are arguments of each call. `server_url` defaults to `https://github.com`.
Pass it for a GitHub Enterprise server:

```python
heph.gh.release_asset(
    name = "tool",
    repo = "platform/tool",
    tag = "v1.2.0",
    asset = "tool-linux-amd64.tar.gz",
    server_url = "https://github.example.com",
    extract = True,
)
```

They are not plugin options, because one workspace can fetch from more than one
server. A workspace whose own code is on a GitHub Enterprise server can still
fetch a public tool from github.com. Leave both arguments out:

```python
heph.gh.release_asset(name = "gh", repo = "cli/cli", tag = "v2.40.0",
                      asset = "gh_2.40.0_linux_amd64.tar.gz", extract = True)
```

`api_url` is where private assets are looked up and fetched. Its default comes
from the `server_url` of the same call:

- `https://api.github.com` when `server_url` is `https://github.com`;
- `{server_url}/api/v3` for any other server. GitHub Enterprise serves its API
  there.

Both arguments follow the same rules:

- Each is a scheme (`https://` or `http://`), a host and an optional path, with
  no query, fragment or whitespace. Trailing `/`s are dropped.
- A `user:password@` in either is refused, because the URL appears in every
  declared target and log line. A token goes in `credentials`.
- `http://github.com` is refused, because github.com is https only.
- Anything else fails the call, and the error names the argument.

Both URLs are in the config of the declared targets, so they are part of the
cache keys of those targets. The same asset from two servers is two cache
entries.

The plugin's only options are those of its Actions hook, under `hook:`. The
hook is built only with `hook: {enable: true}`
([GHA_REPORTING.md](GHA_REPORTING.md#options-and-when-the-hook-runs)). To use the plugin only for release
assets, set no `options:`. Its `gha` hook then does nothing. The library
returns a hook in both cases, because its manifest's `entries` must list
exactly the kinds it creates.

## Unpacking rules

With `extract = True`, `archive.extract` unpacks the archive, in-process and
with the same code on every supported platform. The archive is untrusted input.
[ARCHIVE.md](ARCHIVE.md#unpacking-rules) has the rules that apply to it: paths,
links, modes, duplicates, bounds and `strip_components`.

The call's `format`, `strip_components`, `include`, `support_files`,
`executable`, `max_bytes`, `max_entries` and `out` are forwarded to
`archive.extract` as passed. The bounds are not hashed, and the extracted tree
is cached as a pure function of the archive's bytes.

## Private repositories

A private asset's download URL takes no token. GitHub serves the asset through
the API, by an asset id that only the API can give. So with `credentials` the
function declares three targets instead of one fetch. Only `http_fetch` uses
the network:

- `<name>_release`: an `http_fetch` of
  `{api_url}/repos/{repo}/releases/tags/{tag}`, with the credentials and
  `unpinned = True`. Here the tag is one segment, with its `/`s as `%2F`.
- `<name>_url`: a `gh.asset_url` that finds the asset named `asset` in that
  JSON and writes its API URL.
  - It refuses a URL outside `{api_url}/`, because the next fetch sends the
    credentials to that URL.
  - A name that the release does not have fails here. The error lists the names
    that it does have.
  - `gh.asset_url` is internal to this function. Do not write targets with it,
    because its config may change without notice.
- The asset (`name`, or `<name>_archive` with `extract`): an `http_fetch` with
  `url = "${read://<pkg>:<name>_url}"` (`docs/DEFERRED_VALUES.md`),
  `Accept: application/octet-stream`, the credentials and `sha256`. It also has
  `refresh = [":<name>_release"]`, so a 404 there names the command that
  fetches the JSON again.

The release JSON is cached by its URL and headers, so a warm build makes no API
call. The JSON holds download counts, so its bytes change with every download
and it cannot take a `sha256`. `unpinned = True` says so, and `http_fetch` does
not warn about it. If you pin the asset, the build has no warning.

The JSON is cached **locally only** by default, because it holds more than the
asset's URL. It holds the release notes, every asset's name, size and id, and
the logins of the people who uploaded them. The `cache` argument decides:

- Only `cache = {"remote": True}`, written like that, puts the JSON in the
  remote cache with the other targets. Anyone who can read that cache can then
  read it.
- Any other `cache` gives the JSON its `enabled` and `history`, and keeps the
  JSON local. `cache = True` or `{"history": 3}` sends the asset to the remote
  cache but not the JSON.
- `cache = False` caches nothing, so every build looks the release up again.
  That is one API call per private asset per build.

A cached JSON is a snapshot of the release when it was fetched, and its key is
the tag, not the content. It can be out of date in two ways:

- **The asset was uploaded again under the same name.** It has a new id, but
  the cached JSON still names the old one. The asset fetch fails with a 404.
  The error names `//<pkg>:<name>_url`, the target that the URL came from, and
  prints the command below.
- **The JSON was fetched after the release was created but before the asset was
  uploaded.** The JSON does not have the asset, so `<name>_url` fails with
  `the release has no asset named …`. The error prints the command below.

In both cases, fetch the JSON again with
`heph run --force //<pkg>:<name>_release`, then build again. A forced run
overwrites the cached entry. If the entry is also in the remote cache, a machine
that writes the remote cache overwrites it there too. A read-only client
refreshes only its own entry.

The credential is a netrc presentation for the API host (`docs/CREDENTIALS.md`).
`heph.gh.netrc()` writes it for any source that yields a `token`:

```python
target(
    name    = "github",
    driver  = "auth.credential",
    # Set in Actions; give the job `permissions: contents: read`. Locally, a
    # personal access token that can read the repository.
    sources = [heph.auth.env(["GITHUB_TOKEN"], kind = "bearer")],
    present = heph.gh.netrc(),   # api.github.com
)

heph.gh.release_asset(
    name = "tool",
    repo = "acme/private-tool",
    tag = "v1.0",
    asset = "tool-linux-amd64",
    sha256 = "…",
    credentials = [":github"],
)
```

For GitHub Enterprise, give the server's host:
`heph.gh.netrc("github.acme.com")`. The job's token reads only its own
repository. For a repository in another organization,
[a GitHub App](plugins/gh.md#a-github-app-private-repositories-of-another-organization)
can be the source instead.

The API answers the asset fetch with a redirect to its storage host. The
credential is not sent there, because `http_fetch` drops it on any redirect to
another origin.

### Troubleshooting private assets

- 401, 403 or 404 on `<name>_release` has three possible causes:
  - The token is missing, expired or cannot read the repository. GitHub answers
    404, not 403, for a private repository that the token cannot see.
  - The netrc `machine` is not the `api_url` host.
  - The `repo` or `tag` is misspelled.
- `the release has no asset named …` on `<name>_url`: the error lists the
  names that the release has. If the asset is on the release now, the cached
  JSON is older than its upload. Run
  `heph run --force //<pkg>:<name>_release`.
- 401, 403 or 404 on the asset fetch (`name`, or `<name>_archive`): the token
  can read the release but not the asset. A `checksum mismatch` there is a
  wrong `sha256`, as for a public asset.
- 404 on the asset fetch after the asset was uploaded again: the cached
  release JSON names its old id. The error names `//<pkg>:<name>_url`, where
  the URL came from. It prints the exact command that fixes it:
  `heph run --force //<pkg>:<name>_release`, not the uncached `_url`.
- An identity without access to the repository gets a 404 on `<name>_release`
  only when the JSON is not cached. Another identity may have put the JSON in
  the same local cache or in the remote one. Then this identity gets the JSON,
  and fails at the asset fetch. If the asset is in the cache too, it reads the
  asset from there.
