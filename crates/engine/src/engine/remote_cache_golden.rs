//! Golden bytes for the remote cache, captured from N-1 — the stage-3 tip,
//! 04424474a — **before** the cache backends move behind the plugin seam.
//!
//! What a remote cache holds is shared between heph versions: an N-1 and an N
//! heph read and write one bucket. So the object keys, the manifest's bytes and
//! the objects a put writes must not move when the code producing them does.
//! Every expected value here was printed by the N-1 code and pasted in; none of
//! it may be regenerated from newer code. A diff here is a format change, not
//! a fixture to refresh.
//!
//! The fixture revision is consistent the way a real one is (each blob's
//! decoded size is the manifest's, the manifest names the target and `hashin`
//! it is stored under, one blob is empty), so the checks core adds on what a
//! backend returns must still accept what N-1 wrote:
//! [`n_minus_1_objects_read_back`] pulls it through them into a local cache.
//!
//! The per-scheme object paths are computed with no network: building a store
//! client opens no connection.

use super::*;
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

/// The spec's N-1↔N golden test (D23): keys here, manifest bytes in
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

/// The remote names of the manifest and of each blob encoding, and the local
/// v3 names they map to and back from.
#[test]
fn object_names_are_byte_identical_across_versions() {
    use crate::engine::cache_codec::{entry_name, v3_entry_name};
    assert_eq!(REMOTE_MANIFEST, "manifest-v2.borsh");
    assert_eq!(REMOTE_MANIFEST_VERSION, "2.0.0");
    for (encoding, remote, local) in [
        (ManifestArtifactEncoding::None, "out.raw", "v3.out.raw"),
        (ManifestArtifactEncoding::Zstd, "out.zst", "v3.out.zst"),
    ] {
        assert_eq!(entry_name("out", &encoding), remote);
        assert_eq!(v3_entry_name("out", &encoding), local);
        assert_eq!(remote_entry_name(local), remote);
        assert_eq!(local_entry_name_of_remote(remote), local);
    }
}

/// `hello` as N-1's zstd writer stored it (`cache_codec` at 04424474a, its
/// test `encode`): one checksummed frame, then the seek table's skippable
/// frame. The remote keeps blobs verbatim, so this is the object's bytes.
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

/// The per-scheme object path of a key: the URI's path is the prefix, the key
/// joins under it. `(uri, path of the manifest key)`.
const SCHEME_PATHS: &[(&str, &str)] = &[
    ("s3://bucket", "p/t/abc/manifest-v2.borsh"),
    ("s3://bucket/", "p/t/abc/manifest-v2.borsh"),
    ("s3://bucket/repo-a", "repo-a/p/t/abc/manifest-v2.borsh"),
    ("s3://bucket/a%20b/c/", "a b/c/p/t/abc/manifest-v2.borsh"),
    ("s3a://bucket/repo", "repo/p/t/abc/manifest-v2.borsh"),
    ("gs://bucket", "p/t/abc/manifest-v2.borsh"),
    ("gs://bucket/repo", "repo/p/t/abc/manifest-v2.borsh"),
    ("az://container/repo", "repo/p/t/abc/manifest-v2.borsh"),
    ("adl://container/repo", "repo/p/t/abc/manifest-v2.borsh"),
    ("azure://container/repo", "repo/p/t/abc/manifest-v2.borsh"),
    (
        "abfs://fs@acct.dfs.core.windows.net/repo",
        "repo/p/t/abc/manifest-v2.borsh",
    ),
    (
        "abfss://fs@acct.dfs.core.windows.net/repo",
        "repo/p/t/abc/manifest-v2.borsh",
    ),
    (
        "http://localhost:8080/cache/repo",
        "cache/repo/p/t/abc/manifest-v2.borsh",
    ),
    ("https://example.com", "p/t/abc/manifest-v2.borsh"),
    ("memory:///", "p/t/abc/manifest-v2.borsh"),
    ("memory:///stub", "stub/p/t/abc/manifest-v2.borsh"),
    ("file:///srv/cache", "srv/cache/p/t/abc/manifest-v2.borsh"),
];

/// No credential: the golden test builds stores and never reads one.
struct NoCredential;

#[async_trait::async_trait]
impl hplugin::cache_backend::BackendContext for NoCredential {
    async fn material(&self) -> anyhow::Result<hplugin::credential::Material> {
        anyhow::bail!("this cache names no credential")
    }
}

/// The object path of `key` under `uri`, built by whoever owns the scheme
/// now: the vendor plugins for s3/gs/az, core for the rest.
fn object_path_under(uri: &str, env: &[(String, String)], key: &str) -> anyhow::Result<String> {
    let req = hplugin::cache_backend::OpenRequest {
        uri: uri.to_owned(),
        concurrency: 4,
        endpoint: None,
        region: None,
        cache_env_prefix: String::new(),
        env: env.to_vec(),
        credentialed: false,
    };
    let ctx = || -> std::sync::Arc<dyn hplugin::cache_backend::BackendContext> {
        std::sync::Arc::new(NoCredential)
    };
    let scheme = uri.split_once("://").map_or("", |(s, _)| s);
    let path = match scheme {
        "s3" | "s3a" => hplugin_aws::backend::build(&req, None)?.object_path(key),
        "gs" => hplugin_gcp::build(&req, ctx())?.object_path(key),
        "az" | "adl" | "azure" | "abfs" | "abfss" => {
            hplugin_azure::open_backend(&req, ctx())?.object_path(key)
        }
        _ => remote_cache_objstore::from_uri_with_env(
            uri,
            4,
            &StoreOptions::default(),
            env.to_vec(),
        )?
        .object_path(key),
    };
    Ok(path.as_ref().to_owned())
}

#[test]
fn object_paths_per_scheme_are_byte_identical_across_versions() {
    let env: Vec<(String, String)> = [
        ("AWS_REGION", "us-east-1"),
        ("AZURE_STORAGE_ACCOUNT_NAME", "a"),
        ("HEPH_GCS_BEARER_TOKEN", "t"),
    ]
    .iter()
    .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
    .collect();
    for (uri, want) in SCHEME_PATHS {
        let got = object_path_under(uri, &env, "p/t/abc/manifest-v2.borsh")
            .unwrap_or_else(|e| panic!("build backend for {uri}: {e:#}"));
        assert_eq!(got, *want, "object path under {uri}");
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

/// `objects`, placed in a `file://` cache as N-1 laid them out, pulled
/// through [`Engine::pull_remote_blobs`] into a fresh local cache: the path a
/// remote hit takes, D31's size checks included. Returns whether every blob
/// was served, the engine, and the local names of the revision's blobs.
async fn pull_n_minus_1_revision(
    dir: &Path,
    objects: &[(&str, Vec<u8>)],
) -> (bool, Arc<crate::engine::Engine>, Vec<String>) {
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
    let local: Vec<String> = rev
        .manifest
        .artifacts
        .iter()
        .map(|a| local_entry_name_of_remote(&a.name))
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

/// N-1's objects, placed in a `file://` cache as N-1 wrote them, are a hit:
/// the manifest decodes, every blob is present, passes the checks a pull
/// makes (D31: the zstd blob's seek table, each blob's decoded size against
/// the manifest) and is committed to the local cache byte for byte, the empty
/// one included.
#[tokio::test]
async fn n_minus_1_objects_read_back() {
    use std::io::Read;
    let dir = hcore::fsutil::tempdir().expect("tempdir");
    let objects = fixture_objects();
    let (served, engine, local) = pull_n_minus_1_revision(dir.path(), &objects).await;
    assert!(served, "every blob N-1 wrote passes the pull's checks");
    let addr = mk_addr("p", "t", &[]);
    for name in &local {
        // `exists`, not `exists_committed`: the local cache writes behind, and
        // this waits for the pull's commit to land.
        assert!(
            engine
                .local_cache
                .exists(&addr, "abc123", name)
                .expect("local exists"),
            "{name} is committed to the local cache"
        );
        let key = format!("p/t/abc123/{}", remote_entry_name(name));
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
