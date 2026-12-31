//! Golden bytes for the remote cache, captured from an older heph. N-1 is that
//! heph, commit `04424474a`: the cache backends are not plugins there.
//!
//! What a remote cache holds is shared between heph versions: an N-1 and an N
//! heph read and write one bucket. So the object keys, the manifest's bytes and
//! the objects a put writes must not change when the code that produces them
//! does. The N-1 code printed every N-1 value here. Never regenerate one from
//! newer code. A diff here is a format change, not a fixture to refresh.
//!
//! An upload names its blobs by digest, and N-1 reads those as opaque names.
//! [`an_upload_writes_digest_named_blobs_and_a_v2_manifest`] pins them. The N-1
//! fixtures stay as they are, because older hephs still write them.
//!
//! The fixture revision is consistent, as a real one is. Each blob's decoded
//! size is the manifest's, and the manifest names the target and `hashin` it is
//! stored under. One blob is empty. So the checks that core makes on what a
//! backend returns must accept what N-1 wrote: [`n_minus_1_objects_read_back`]
//! pulls it through them into a local cache.
//!
//! The per-scheme object paths are computed with no network: building a store
//! client opens no connection.

use super::*;
use crate::engine::local_cache::MANIFEST_CURRENT;
use crate::engine::remote_cache_objstore::{self, StoreOptions};
use hconfig::DEFAULT_CACHE_CONCURRENCY;

fn mk_addr(pkg: &str, name: &str, args: &[(&str, &str)]) -> Addr {
    Addr::new(
        hmodel::htpkg::PkgBuf::from(pkg),
        name.to_string(),
        args.iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
    )
}

fn never() -> hcore::hasync::StdCancellationToken {
    hcore::hasync::StdCancellationToken::new()
}

fn def(name: &str, uri: &str) -> RemoteCacheDef {
    RemoteCacheDef {
        name: name.to_string(),
        uri: uri.to_string(),
        read: true,
        write: true,
        concurrency: DEFAULT_CACHE_CONCURRENCY,
        endpoint: None,
        region: None,
        credential: None,
    }
}

type KeyRow = (
    &'static str,
    &'static str,
    &'static [(&'static str, &'static str)],
    &'static str,
    &'static str,
    &'static str,
    &'static str,
);

/// `(package, name, args, hashin, object name)`, then the object key and the
/// revision prefix N-1 computed. The rows cover a plain address, a nested and
/// the root package, args (sorted), every rewrite trigger (unsafe bytes, a
/// slash, an over-long segment, `.`/`..`, the hash marker, non-ASCII, empty).
const KEYS: &[KeyRow] = &[
    (
        "p",
        "t",
        &[],
        "abc123",
        "manifest-v2.borsh",
        "p/t/abc123/manifest-v2.borsh",
        "p/t/abc123",
    ),
    (
        "some/deep/pkg",
        "build",
        &[],
        "0123456789abcdef",
        "out.zst",
        "some/deep/pkg/build/0123456789abcdef/out.zst",
        "some/deep/pkg/build/0123456789abcdef",
    ),
    ("", "root", &[], "h", "log.raw", "root/h/log.raw", "root/h"),
    (
        "p",
        "t",
        &[("os", "linux"), ("arch", "amd64")],
        "h",
        "x",
        "p/t@arch=amd64,os=linux/h/x",
        "p/t@arch=amd64,os=linux/h",
    ),
    (
        "p q",
        "na me",
        &[],
        "h",
        "a b.tar",
        "p_q--46d3b138d413ad99/na_me--7764e392d6bdfb83/h/a_b.tar--be30d3c5fb97a779",
        "p_q--46d3b138d413ad99/na_me--7764e392d6bdfb83/h",
    ),
    (
        "p",
        "t",
        &[],
        "h",
        "dir/file",
        "p/t/h/dir_file--f885c08355b0a6ed",
        "p/t/h",
    ),
    (
        "p",
        "..",
        &[],
        "h",
        ".",
        "p/..--482c632370a33f0e/h/.--ab8a815a3d735ad3",
        "p/..--482c632370a33f0e/h",
    ),
    (
        "p",
        "a--b",
        &[],
        "h",
        "x",
        "p/a--b--a82fb5800b7a7059/h/x",
        "p/a--b--a82fb5800b7a7059/h",
    ),
    (
        "café",
        "t",
        &[],
        "h",
        "naïve",
        "caf_--4c83dbd5f29d367f/t/h/na_ve--ccccbc10c2277808",
        "caf_--4c83dbd5f29d367f/t/h",
    ),
    (
        "p",
        "t",
        &[("k", "a/b")],
        "h",
        "",
        "p/t@k=a_b--c7cd0e0bbc32b882/h/--2d06800538d394c2",
        "p/t@k=a_b--c7cd0e0bbc32b882/h",
    ),
];

/// A 200-byte target name: truncated to the 96-byte cap, then hashed.
const LONG_NAME_KEY: &str = "p/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa--ac2bd404bce6c995/h/x";

/// N computes the same object keys as N-1. The manifest's bytes are checked in
/// [`manifest_bytes_are_byte_identical_across_versions`].
#[test]
fn object_keys_and_manifests_are_byte_identical_across_versions() {
    assert_eq!(
        hex::encode(borsh::to_vec(&fixture_manifest()).expect("serialize manifest")),
        MANIFEST
    );
    for (pkg, name, args, hashin, object, key, prefix) in KEYS {
        let addr = mk_addr(pkg, name, args);
        assert_eq!(
            RemoteCacheSet::key(&addr, hashin, object),
            *key,
            "key of {pkg:?} {name:?} {args:?} {object:?}"
        );
        assert_eq!(
            RemoteCacheSet::revision_prefix(&addr, hashin),
            *prefix,
            "revision prefix of {pkg:?} {name:?} {args:?}"
        );
    }
    let long = "a".repeat(200);
    assert_eq!(
        RemoteCacheSet::key(&mk_addr("p", &long, &[]), "h", "x"),
        LONG_NAME_KEY
    );
}

/// The remote name of the manifest, and of a blob whatever its local name is:
/// one this heph built, one it mirrored, or one an older heph named. The digest
/// of `hello` comes from the C `libblake3`.
#[test]
fn object_names_are_byte_identical_across_versions() {
    use crate::engine::cache_codec::entry_name;
    const HELLO: &str = "ea8f163db38682925e4491c5e58d4bb3506ef8c14eb78a86e908c5624a67200f";
    assert_eq!(REMOTE_MANIFEST, "manifest-v2.borsh");
    assert_eq!(REMOTE_MANIFEST_VERSION, "2.0.0");
    let digest = blake3::hash(b"hello");
    for (encoding, entry) in [
        (ManifestArtifactEncoding::None, "out.raw"),
        (ManifestArtifactEncoding::Zstd, "out.zst"),
    ] {
        assert_eq!(entry_name("out", &encoding), entry);
        let want = format!("c{HELLO}.{entry}");
        for local in [
            Generation::fresh().entry_name("out", &encoding),
            format!("v3.c{HELLO}.{entry}"),
            format!("v3.{entry}"),
            entry.to_owned(),
        ] {
            assert_eq!(remote_entry_name(&local, &digest), want, "{local}");
        }
        // Verbatim in an object key.
        assert_eq!(
            RemoteCacheSet::key(&mk_addr("p", "t", &[]), "h", &want),
            format!("p/t/h/{want}")
        );
    }
}

/// `hello` as N-1's zstd writer stored it (the test `encode` of `cache_codec` at
/// commit `04424474a`): one checksummed frame, then the skippable frame of the
/// seek table. The remote keeps blobs verbatim, so these are the object's bytes.
const OUT_ZST: &str =
    "28b52ffd240529000068656c6c6fa36d9f885e2a4d181100000012000000050000000100000000b1ea928f";

/// The fixture revision's manifest, borsh, as N-1 wrote it.
const MANIFEST: &str = "05000000322e302e30050000002f2f703a74060000006162633132330300000002000000683100000000070000006f75742e7a73740500000000000000000002020000006832040000006c6f6773070000006c6f672e726177000000000000000001010002000000683301000000670600000073662e7261770700000000000000020000";

fn fixture_manifest() -> RemoteManifest {
    let artifact = |hashout: &str,
                    group: &str,
                    name: &str,
                    size: u64,
                    r#type: ManifestArtifactType,
                    content_type: ManifestArtifactContentType,
                    encoding: ManifestArtifactEncoding| RemoteManifestArtifact {
        hashout: hashout.to_string(),
        group: group.to_string(),
        name: name.to_string(),
        size,
        r#type,
        content_type,
        encoding,
    };
    RemoteManifest {
        version: REMOTE_MANIFEST_VERSION.to_string(),
        target: "//p:t".to_string(),
        hashin: "abc123".to_string(),
        artifacts: vec![
            artifact(
                "h1",
                "",
                "out.zst",
                5,
                ManifestArtifactType::Output,
                ManifestArtifactContentType::Tar,
                ManifestArtifactEncoding::Zstd,
            ),
            artifact(
                "h2",
                "logs",
                "log.raw",
                0,
                ManifestArtifactType::Log,
                ManifestArtifactContentType::Cpio,
                ManifestArtifactEncoding::None,
            ),
            artifact(
                "h3",
                "g",
                "sf.raw",
                7,
                ManifestArtifactType::SupportFile,
                ManifestArtifactContentType::Tar,
                ManifestArtifactEncoding::None,
            ),
        ],
    }
}

/// Every object of the fixture revision, by key, as N-1 stores it.
fn fixture_objects() -> Vec<(&'static str, Vec<u8>)> {
    vec![
        ("p/t/abc123/log.raw", Vec::new()),
        (
            "p/t/abc123/manifest-v2.borsh",
            hex::decode(MANIFEST).expect("manifest hex"),
        ),
        (
            "p/t/abc123/out.zst",
            hex::decode(OUT_ZST).expect("zstd hex"),
        ),
        ("p/t/abc123/sf.raw", b"support".to_vec()),
    ]
}

#[test]
fn manifest_bytes_are_byte_identical_across_versions() {
    let bytes = borsh::to_vec(&fixture_manifest()).expect("serialize manifest");
    assert_eq!(hex::encode(&bytes), MANIFEST);
    // And N-1's bytes decode to the same manifest, which re-encodes unchanged.
    let decoded: RemoteManifest =
        borsh::from_slice(&hex::decode(MANIFEST).expect("hex")).expect("decode N-1 manifest");
    assert_eq!(borsh::to_vec(&decoded).expect("re-encode"), bytes);
    // The blob is in the seekable format and really decodes to the size the
    // manifest records.
    let stored = hex::decode(OUT_ZST).expect("hex");
    let decoder = crate::engine::cache_codec::SeekableDecoder::open(Box::new(
        std::io::Cursor::new(stored.clone()),
    ))
    .expect("N-1's blob ends with a seek table");
    assert_eq!(decoder.decoded_len(), 5);
    let out = zstd::decode_all(&stored[..]).expect("decode zstd");
    assert_eq!(out, b"hello");
}

/// The digest of each fixture blob's stored bytes, by entry name. They come from
/// the C `libblake3`, which is not the implementation the upload uses.
const BLOB_DIGESTS: &[(&str, &str)] = &[
    (
        "log.raw",
        "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262",
    ),
    (
        "out.zst",
        "a03fdbe92d4a63b399c7de34a18fbea1c3846f0cd2cd96c2f1ad7f369e088b2b",
    ),
    (
        "sf.raw",
        "7fdb0d63a7f44dc0431de4bf2d02f56a8844a181eee8a92c3d9c118ed6b1e7b8",
    ),
];

/// [`MANIFEST`] as this heph uploads it: the same bytes but for the three names.
const DIGEST_MANIFEST: &str = "05000000322e302e30050000002f2f703a740600000061626331323303000000020000006831000000004900000063613033666462653932643461363362333939633764653334613138666265613163333834366630636432636439366332663161643766333639653038386232622e6f75742e7a73740500000000000000000002020000006832040000006c6f67734900000063616631333439623966356639613161366130343034646561333664636339343939626362323563396164633131326237636339613933636165343166333236322e6c6f672e726177000000000000000001010002000000683301000000674800000063376664623064363361376634346463303433316465346266326430326635366138383434613138316565653861393263336439633131386564366231653762382e73662e7261770700000000000000020000";

/// What an upload writes, exactly: each blob's stored bytes under
/// `c<digest>.<entry>`, and the v2 manifest naming them, whatever the local
/// names are. Two uploads from different generations are the same objects.
#[tokio::test]
async fn an_upload_writes_digest_named_blobs_and_a_v2_manifest() {
    use std::io::Write as _;
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let remote = dir.path().join("remote");
    std::fs::create_dir_all(&remote).expect("mkdir remote");
    let mut engine = Arc::new(
        crate::engine::Engine::new(crate::engine::Config::for_tests(dir.path().join("engine")))
            .expect("engine"),
    );
    Arc::get_mut(&mut engine)
        .expect("engine must not be shared yet")
        .remote_caches = RemoteCacheSet::new(
        &[def("golden", &format!("file://{}", remote.display()))],
        dir.path().join("home"),
    )
    .expect("build set")
    .into();
    let addr = mk_addr("p", "t", &[]);

    let mut want: Vec<(String, Vec<u8>)> = BLOB_DIGESTS
        .iter()
        .map(|(entry, digest)| {
            let (_, bytes) = fixture_objects()
                .into_iter()
                .find(|(key, _)| key.ends_with(entry))
                .expect("a fixture blob");
            (format!("p/t/abc123/c{digest}.{entry}"), bytes)
        })
        .collect();
    want.push((
        "p/t/abc123/manifest-v2.borsh".to_owned(),
        hex::decode(DIGEST_MANIFEST).expect("hex"),
    ));
    want.sort();

    for _ in 0..2 {
        // As a build stores it: each call names the blobs by a new generation.
        let local = local_manifest_from_remote(&fixture_manifest(), "abc123");
        let put = |name: &str, bytes: &[u8]| {
            let mut w = engine
                .local_cache
                .writer(&addr, "abc123", name)
                .expect("local writer");
            w.write_all(bytes).expect("write");
            w.commit().expect("commit");
        };
        for (a, remote) in local.artifacts.iter().zip(fixture_manifest().artifacts) {
            let (_, bytes) = fixture_objects()
                .into_iter()
                .find(|(key, _)| key.ends_with(&remote.name))
                .expect("a fixture blob");
            put(&a.name, &bytes);
        }
        put(
            MANIFEST_CURRENT,
            &borsh::to_vec(&local).expect("serialize local manifest"),
        );
        engine.upload_to_remote(&addr, "abc123").await;
        assert_eq!(walk(&remote), want);
    }
}

/// The per-scheme object path of a key: the URI's path is the prefix, and the
/// key joins under it. Each row is `(uri, path of the manifest key)`. These are
/// core's schemes only. The schemes of a plugin are pinned through its crate in
/// `crates/e2e` (`cache_object_paths`).
const SCHEME_PATHS: &[(&str, &str)] = &[
    (
        "http://localhost:8080/cache/repo",
        "cache/repo/p/t/abc/manifest-v2.borsh",
    ),
    ("https://example.com", "p/t/abc/manifest-v2.borsh"),
    ("memory:///", "p/t/abc/manifest-v2.borsh"),
    ("memory:///stub", "stub/p/t/abc/manifest-v2.borsh"),
    ("file:///srv/cache", "srv/cache/p/t/abc/manifest-v2.borsh"),
];

#[test]
fn object_paths_per_scheme_are_byte_identical_across_versions() {
    for (uri, want) in SCHEME_PATHS {
        let got =
            remote_cache_objstore::from_uri_with_env(uri, 4, &StoreOptions::default(), Vec::new())
                .unwrap_or_else(|e| panic!("build backend for {uri}: {e:#}"))
                .object_path("p/t/abc/manifest-v2.borsh");
        assert_eq!(got.as_ref(), *want, "object path under {uri}");
    }
}

/// Write the fixture blobs to temp files and `put_revision` them, as an
/// upload does.
async fn put_fixture(set: &RemoteCacheSet, scratch: &Path) {
    let mut blobs = Vec::new();
    for (key, bytes) in fixture_objects() {
        let name = key.rsplit('/').next().expect("object name");
        if name == REMOTE_MANIFEST {
            continue;
        }
        let path = scratch.join(name);
        std::fs::write(&path, &bytes).expect("write blob");
        blobs.push((name.to_string(), path));
    }
    let manifest = hex::decode(MANIFEST).expect("hex");
    set.put_revision(&mk_addr("p", "t", &[]), "abc123", &manifest, &blobs)
        .await;
}

/// Every file under `root`, as `(relative path, bytes)`, sorted.
fn walk(root: &Path) -> Vec<(String, Vec<u8>)> {
    fn go(root: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) {
        for entry in std::fs::read_dir(dir).expect("read dir") {
            let path = entry.expect("dir entry").path();
            if path.is_dir() {
                go(root, &path, out);
            } else {
                let rel = path
                    .strip_prefix(root)
                    .expect("under root")
                    .components()
                    .map(|c| c.as_os_str().to_string_lossy().into_owned())
                    .collect::<Vec<_>>()
                    .join("/");
                out.push((rel, std::fs::read(&path).expect("read object")));
            }
        }
    }
    let mut out = Vec::new();
    go(root, root, &mut out);
    out.sort();
    out
}

fn want_objects() -> Vec<(String, Vec<u8>)> {
    fixture_objects()
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect()
}

/// A put through a `file://` cache writes exactly N-1's objects: the same
/// keys, the same bytes, nothing else (no temp or marker files).
#[tokio::test]
async fn a_put_to_a_file_cache_writes_n_minus_1_objects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let remote = dir.path().join("remote");
    let scratch = dir.path().join("scratch");
    std::fs::create_dir_all(&remote).expect("mkdir remote");
    std::fs::create_dir_all(&scratch).expect("mkdir scratch");
    let set = RemoteCacheSet::new(
        &[def("golden", &format!("file://{}", remote.display()))],
        dir.path().join("home"),
    )
    .expect("build set");
    put_fixture(&set, &scratch).await;
    assert_eq!(walk(&remote), want_objects());
}

/// The same through a `memory://` cache, read back through the backend.
#[tokio::test]
async fn a_put_to_a_memory_cache_writes_n_minus_1_objects() {
    let dir = tempfile::tempdir().expect("tempdir");
    let set = RemoteCacheSet::new(
        &[def("golden", "memory:///golden")],
        dir.path().join("home"),
    )
    .expect("build set");
    put_fixture(&set, dir.path()).await;
    let backend = &set.caches.first().expect("one cache").backend;
    let mut names = backend
        .list_names("p/t/abc123")
        .await
        .expect("list revision");
    names.sort();
    let mut got = Vec::new();
    for name in names {
        let key = format!("p/t/abc123/{name}");
        let bytes = set
            .read_small(0, &key)
            .await
            .expect("read object")
            .expect("object present");
        got.push((key, bytes));
    }
    assert_eq!(got, want_objects());
}

/// Places `objects` in a `file://` cache as N-1 laid them out, and pulls them
/// through [`Engine::pull_remote_blobs`] into a fresh local cache. That is the
/// path a remote hit takes, with the checks of each blob's size. Returns whether
/// every blob was served, the engine, and the revision's blobs.
async fn pull_n_minus_1_revision(
    dir: &Path,
    objects: &[(&str, Vec<u8>)],
) -> (bool, Arc<crate::engine::Engine>, Vec<RemoteBlob>) {
    let remote = dir.join("remote");
    for (key, bytes) in objects {
        let path = remote.join(key);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, bytes).expect("write object");
    }
    let set = RemoteCacheSet::new(
        &[def("golden", &format!("file://{}", remote.display()))],
        dir.join("home"),
    )
    .expect("build set");
    let mut engine = Arc::new(
        crate::engine::Engine::new(crate::engine::Config::for_tests(dir.join("engine")))
            .expect("engine"),
    );
    Arc::get_mut(&mut engine)
        .expect("engine must not be shared yet")
        .remote_caches = set.into();
    let addr = mk_addr("p", "t", &[]);
    let ctoken = never();
    let rev = engine
        .remote_caches
        .fetch_manifest(&ctoken, &addr, "abc123")
        .await
        .expect("fetch manifest")
        .expect("N-1's manifest is a hit");
    assert_eq!(
        hex::encode(borsh::to_vec(&rev.manifest).expect("encode")),
        MANIFEST
    );
    let local: Vec<RemoteBlob> = local_manifest_from_remote(&rev.manifest, "abc123")
        .artifacts
        .iter()
        .map(|a| rev.blob(a).expect("a mirror matches its remote"))
        .collect();
    assert!(
        engine
            .remote_caches
            .blobs_exist(&ctoken, &rev, &addr, "abc123", &local)
            .await,
        "every blob N-1 wrote is present"
    );
    let served = engine
        .pull_remote_blobs(&ctoken, &addr, "abc123", &rev, &local)
        .await
        .expect("pull N-1's blobs");
    (served, engine, local)
}

/// N-1's objects, placed in a `file://` cache as N-1 wrote them, are a hit. The
/// manifest decodes, and every blob is present. Each blob passes the checks a
/// pull makes: the seek table of a zstd blob, and the decoded size against the
/// manifest. Each blob, even the empty one, is then committed to the local cache
/// byte for byte.
#[tokio::test]
async fn n_minus_1_objects_read_back() {
    use std::io::Read;
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let objects = fixture_objects();
    let (served, engine, local) = pull_n_minus_1_revision(dir.path(), &objects).await;
    assert!(served, "every blob N-1 wrote passes the pull's checks");
    let addr = mk_addr("p", "t", &[]);
    for blob in &local {
        let name = blob.local_name();
        // An older heph may overwrite a plain name, so a pull never stores a
        // blob under one.
        assert!(
            matches!(LocalName::parse(name), LocalName::Generation { .. }),
            "{name}"
        );
        // `exists`, not `exists_committed`: the local cache writes behind, and
        // this waits for the pull's commit to land.
        assert!(
            engine
                .local_cache
                .exists(&addr, "abc123", name)
                .expect("local exists"),
            "{name} is committed to the local cache"
        );
        let key = format!("p/t/abc123/{}", blob.remote);
        let (_, want) = objects
            .iter()
            .find(|(k, _)| *k == key)
            .unwrap_or_else(|| panic!("{key} is a fixture object"));
        let mut got = Vec::new();
        engine
            .local_cache
            .reader(&addr, "abc123", name)
            .expect("local reader")
            .reader
            .read_to_end(&mut got)
            .expect("read local blob");
        assert_eq!(&got, want, "{key} is stored verbatim");
    }
}
