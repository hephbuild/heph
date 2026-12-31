# Cache compression

heph stores cache blobs compressed with zstd (level 1), locally and on the
remote. The code is `crates/engine/src/engine/cache_codec.rs`.

## Format

- heph writes a revision's manifest as `manifest-v3.borsh`. It also reads
  `manifest-v2.borsh`. In both, each artifact's `encoding` says how its blob is
  stored: `Zstd` (entry name `<name>.zst`) or `None` (verbatim, entry name
  `<name>.raw`). Every name a v2 manifest holds has one of the two suffixes.
- A `Zstd` blob is in the zstd seekable format (zstd's
  `contrib/seekable_format`). heph cuts the decoded bytes into 1 MiB frames and
  compresses each frame on its own, with a checksum. A seek table in a skippable
  frame at the end lists each frame's stored and decoded size. The blob is still
  one valid zstd stream, so `zstd -d` and any streaming decoder read it whole.
  Through the seek table, a read at any offset decodes only the frame holding
  it.
- heph always compresses the artifacts it packs itself (raw, file, view). It
  scans a container output (`TarPath`/`CpioPath`) of 1 MiB or more. A tar whose
  payload is already compressed (an OCI image of gzip layers) is stored verbatim,
  and heph can still adopt it by rename. heph compresses anything else.
- A `tmp` revision (an uncacheable target, `--shell`) is stored verbatim. The
  process that wrote it reads it back once, so compressing it would only cost
  CPU.
- `size` in the manifest is the decoded size. `heph tool clean` and `heph tool gc`
  report the stored size of each blob they delete. So a compressed blob counts
  its compressed bytes.
- The spill threshold between `cache.db` and `blobs/` applies to the stored,
  compressed bytes, so more artifacts stay inline.
- A `manifest-v3.borsh` revision names its blobs `v3.g<generation>.<entry name>`.
  - The generation is 16 hex digits, one generation per write of the revision.
    The first 8 are the time the write began, in unix seconds. The other 8 are
    random.
  - So a rebuild never writes over a blob that another run may be reading. It
    replaces only the manifest, last.
  - heph deletes the replaced blobs later (see
    [CACHE_LOCKING.md](CACHE_LOCKING.md#cleanup)), or with the revision. Deleting
    a revision removes everything stored under it.
- The remote stores the local bytes verbatim, with a `manifest-v2.borsh` remote
  manifest. Upload and download copy; neither encodes nor decodes.
- A remote blob is named `c<digest>.<entry name>`. The digest is the BLAKE3 of
  its stored bytes, in 64 lowercase hex digits.
  - In a bucket, the object is `<package>/<name>/<hashin>/c<digest>.<entry name>`.
    A name over 96 bytes is cut there and gets a hash, like every key segment.
  - So an upload never writes different bytes over an object. It overwrites only
    the manifest, last.
  - A revision that two machines built differently leaves the blobs of both
    behind. heph never deletes a remote object: expire them with a lifecycle
    rule.
- heph checks a download against the digest in the name. Bytes that differ are a
  miss, and heph never stores them.
- A local entry finds its blob on the remote by content (type, group, entry name,
  hashout, size, encoding, container format), not by name. When another build
  replaced the remote entry, nothing matches and heph rebuilds the target.
- A mirrored revision names a digest-named blob `v3.<remote name>` locally. A
  blob with a plain name, from an older heph, takes a generation of the mirror's
  own.

## Compatibility

A heph that predates zstd compression reads only `manifest-v1.borsh` and ignores
`encoding`. It never sees a v2 revision, so it rebuilds, and its blobs use
their bare names. A v2 name always ends in `.zst` or `.raw`, and the two
suffixes have one length, so distinct artifacts never share a v2 name. A bare
name can equal a suffixed one only when a target has two artifacts `b` and
`b.zst` (or `b.raw`). heph refuses to cache such a target. Both versions can
share a cache directory or a bucket, within the
[limits](CACHE_LOCKING.md#limits) of sharing a home with an older heph.

- Locally, this version still reads v1 revisions, so an upgrade keeps the cache
  warm. GC deletes every manifest and every blob stored under the revision.
- It never writes a v1 manifest. When the `in_place` fixpoint copies a v1
  revision to a new key, the copy is a v3 revision with a generation of its
  own. heph copies each blob verbatim to `v3.g<generation>.<name>.raw`, so the v3
  manifest names no bare blob.
- A local v1 manifest can name blobs that are not local: an older heph mirrored
  the manifest from the remote and fetched blobs only when it needed them. This
  version cannot fetch them, because the remote holds only v2 names. So it
  rebuilds the target.
- This version does not read v1 (gzip) entries on the remote. A fallback would
  add a round trip to every miss. The remote is cold once after an upgrade.
- Some older versions read v2 remote manifests but predate digest names. For such
  a heph:
  - It reads a digest-named entry: it fetches whatever name the manifest gives,
    without checking the digest.
  - It uploads plain `<entry name>` blobs, which it overwrites in place. This
    version reads those too, and checks only their decoded size.
  - One overwrite between this version's read of the manifest and its read of the
    blob is enough to serve another build's bytes, when the sizes match.

## What a compressed blob gives up

The `CacheArtifact` of a compressed blob still has a seekable reader, which
decodes through the seek table. A FUSE slot decodes the blob only where it is
read. heph builds the tar index from the headers and decodes only the frames that
hold one. A random read decodes up to one frame (1 MiB).

The layer holds no open reader between reads. So a layer with no plain file reads
whole 1 MiB frames and keeps them in a process-wide cache of decoded chunks. The
cache holds 32 MiB, evicts the least recently used chunk first, and its key is
the layer and the frame. The kernel reads one frame in parts of 128 KiB, and heph
then decodes that frame once, not eight times. A layer backed by a plain file
reads exactly what was asked.

Two things are lost:

- There is no plain file. `file_path()` is `None`, so a plugin streams the
  blob instead of opening the file.
- heph cannot adopt the output into the cache by rename. It compresses the output
  on the way in.

A container whose payload is already compressed is stored verbatim and keeps
both.

## Frame size

Frames are 1 MiB of decoded data. Each frame starts with an empty window, so
smaller frames compress worse. A random read decodes a whole frame, so larger
frames make it slower. At 1 MiB the blob is 0.5–1.1% larger than a single zstd
frame of the same data:

| sample | one frame | 1 MiB frames |
|---|---|---|
| Go `.a` archives, 116 MB | 4.58x | 4.56x |
| Rust rlibs, 129 MB | 3.54x | 3.52x |
| native binaries, 59 MB | 2.55x | 2.52x |
| Go source, 21 MB | 3.27x | 3.25x |

Both forms decode at about 1.5–1.7 GB/s in-process.

## Why zstd -1

These numbers were measured single-threaded with the CLI tools on real build
outputs (macOS, arm64):

| sample | gzip -1 | gzip -6 | zstd -1 | zstd -3 | lz4 |
|---|---|---|---|---|---|
| Go `.a` archives, 116 MB | 3.94x, 181 MB/s | 4.73x, 51 MB/s | 4.58x, 582 MB/s | 4.86x, 527 MB/s | 3.00x, 443 MB/s |
| Rust rlibs, 129 MB | 3.26x, 158 MB/s | 3.63x, 51 MB/s | 3.53x, 724 MB/s | 3.88x, 513 MB/s | 2.55x |
| native binaries, 59 MB | 2.41x, 110 MB/s | 2.61x, 45 MB/s | 2.53x, 624 MB/s | 2.84x, 432 MB/s | 1.89x |
| Go source, 21 MB | 2.88x | 3.31x | 3.27x | 3.52x | 2.20x |

The speeds in the table are compression speeds.

- zstd -1 compresses about as well as gzip -6, and is 3.2 to 5.7 times as fast as
  gzip -1.
- zstd decodes at about 1 GB/s, against about 350 MB/s for gzip.
- lz4 loses 25–35% of the ratio of zstd -1. Its speed was recorded only for the Go
  archives, where it was slower than zstd -1 (443 MB/s against 582 MB/s).
- The gzip -6 that the remote used before zstd ran through miniz_oxide, which is
  slower than the CLI numbers above.
