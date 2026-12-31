//! What the store builds from an asset, what it refuses, how it handles builds that run at the
//! same time, and when it removes an entry.

use super::*;
use crate::files::FILES_HEADER;
use crate::key::unpack_version;
use crate::source::MAX_CONCURRENT_DOWNLOADS;
use archive::decode::{Decoder, Encoding};
use archive::{LimitExceeded, TreeViolation};
use std::os::unix::fs::PermissionsExt as _;
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

fn never() -> bool {
    false
}

fn sha(bytes: &[u8]) -> [u8; 32] {
    sha2::Sha256::digest(bytes).into()
}

fn variant(encoding: Encoding, bytes: &[u8]) -> Variant {
    Variant {
        encoding,
        executable: false,
        checksum: Checksum::from_digest(sha(bytes)),
    }
}

/// A store under `tmp` with a gate of its own, so tests do not share the
/// process-wide one.
fn store_in(tmp: &Path) -> Store {
    Store::new(tmp.join("store")).with_gate(Arc::new(DownloadGate::new(8)))
}

/// In-memory bytes under a url-like name, counting its fetches.
struct Bytes {
    name: String,
    data: Vec<u8>,
    fetches: AtomicUsize,
}

impl Bytes {
    fn new(name: &str, data: impl Into<Vec<u8>>) -> Self {
        Self {
            name: name.to_owned(),
            data: data.into(),
            fetches: AtomicUsize::new(0),
        }
    }

    fn fetches(&self) -> usize {
        self.fetches.load(Ordering::SeqCst)
    }
}

impl Source for Bytes {
    fn describe(&self) -> String {
        self.name.clone()
    }

    fn fetch(
        &self,
        out: &mut (dyn Write + Send),
        _cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()> {
        self.fetches.fetch_add(1, Ordering::SeqCst);
        out.write_all(&self.data)?;
        Ok(())
    }
}

/// Writes half its bytes, then waits for the test to let it finish.
struct Gated {
    data: Vec<u8>,
    started: Barrier,
    release: Barrier,
}

impl Gated {
    fn new(data: Vec<u8>) -> Self {
        Self {
            data,
            started: Barrier::new(2),
            release: Barrier::new(2),
        }
    }
}

impl Source for Gated {
    fn describe(&self) -> String {
        "gated".to_owned()
    }

    fn fetch(
        &self,
        out: &mut (dyn Write + Send),
        _cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()> {
        let (a, b) = self.data.split_at(self.data.len() / 2);
        out.write_all(a)?;
        out.flush()?;
        self.started.wait();
        self.release.wait();
        out.write_all(b)?;
        Ok(())
    }
}

/// A regular file (`Some(bytes)`) or a directory (`None`) in a fixture.
type Entry<'a> = (&'a str, Option<&'a [u8]>, u32);

fn tar_of(entries: &[Entry<'_>]) -> Vec<u8> {
    let mut b = tar::Builder::new(Vec::new());
    for (path, data, mode) in entries {
        let mut h = tar::Header::new_gnu();
        h.set_mode(*mode);
        let data = match data {
            Some(d) => {
                h.set_entry_type(tar::EntryType::Regular);
                *d
            }
            None => {
                h.set_entry_type(tar::EntryType::Directory);
                &[][..]
            }
        };
        h.set_size(data.len() as u64);
        b.append_data(&mut h, path, data).unwrap();
    }
    b.into_inner().unwrap()
}

fn zip_of(entries: &[Entry<'_>]) -> Vec<u8> {
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (path, data, mode) in entries {
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .unix_permissions(*mode);
        match data {
            Some(d) => {
                w.start_file(*path, opts).unwrap();
                w.write_all(d).unwrap();
            }
            None => w.add_directory(*path, opts).unwrap(),
        }
    }
    w.finish().unwrap().into_inner()
}

fn zst(bytes: &[u8]) -> Vec<u8> {
    zstd::stream::encode_all(bytes, 3).unwrap()
}

fn gz(bytes: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    e.write_all(bytes).unwrap();
    e.finish().unwrap()
}

/// `payload` for a file encoding, the tree `entries` for an archive one,
/// encoded as `encoding`.
fn encode(encoding: Encoding, payload: &[u8], entries: &[Entry<'_>]) -> Vec<u8> {
    match encoding {
        Encoding::Identity => payload.to_vec(),
        Encoding::Zstd => zst(payload),
        Encoding::Gzip => gz(payload),
        Encoding::Tar => tar_of(entries),
        Encoding::TarZstd => zst(&tar_of(entries)),
        Encoding::TarGzip => gz(&tar_of(entries)),
        Encoding::Zip => zip_of(entries),
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o7777
}

/// Everything of `key` in the layout directory, by name.
fn on_disk(store: &Store, key: &StoreKey) -> Vec<String> {
    let prefix = key.dir_name();
    let mut names: Vec<String> = std::fs::read_dir(store.layout_dir())
        .map(|rd| {
            rd.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with(&prefix))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn age(path: &Path, by: Duration, now: SystemTime) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(now - by)
        .unwrap();
}

fn mtime(path: &Path) -> SystemTime {
    std::fs::metadata(path).unwrap().modified().unwrap()
}

fn chain_has<E: std::error::Error + Send + Sync + 'static>(err: &anyhow::Error) -> Option<&E> {
    err.chain().find_map(|e| e.downcast_ref::<E>())
}

const DAY: Duration = Duration::from_secs(24 * 60 * 60);

const TREE: &[Entry<'_>] = &[
    ("bin/tool", Some(b"#!/bin/sh\necho hi\n"), 0o700),
    ("lib/a.star", Some(b"def a(): pass\n"), 0o640),
    ("lib/sub/b.txt", Some(b"b\n"), 0o600),
    ("empty/", None, 0o755),
    ("README", Some(b"readme\n"), 0o644),
];

/// `identity`, `zstd` and `gzip` give one file; `tar`, `tar+zstd`,
/// `tar+gzip` and `zip` give a directory. An unknown encoding cannot reach the
/// store: the manifest parser refuses it with "upgrade heph".
#[test]
fn every_encoding_materializes() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    let payload = b"the payload\n".repeat(100);
    for encoding in Encoding::ALL {
        let bytes = encode(encoding, &payload, TREE);
        let src = Bytes::new(
            &format!("https://example.invalid/{encoding}"),
            bytes.clone(),
        );
        let held = store
            .ensure(&variant(encoding, &bytes), &src, &never)
            .unwrap();
        assert_eq!(held.is_archive(), encoding.is_archive(), "{encoding}");
        assert!(held.dir().is_dir());
        if encoding.is_archive() {
            let paths: Vec<&str> = held.files().iter().map(|f| f.relpath.as_str()).collect();
            assert_eq!(
                paths,
                ["README", "bin/tool", "lib/a.star", "lib/sub/b.txt"],
                "{encoding}"
            );
            let tool = held.file("bin/tool").unwrap();
            assert_eq!(
                std::fs::read(held.path_of(tool)).unwrap(),
                b"#!/bin/sh\necho hi\n"
            );
            assert!(!held.dir().join("empty").exists(), "{encoding}: empty dir");
        } else {
            assert_eq!(held.files().len(), 1);
            let f = held.file(FILE_TOKEN).unwrap();
            assert_eq!(
                std::fs::read(held.path_of(f)).unwrap(),
                payload,
                "{encoding}"
            );
            assert_eq!(f.sha256, sha(&payload));
        }
    }
    assert_eq!(Encoding::parse("tar+br"), None);
}

/// An `identity` asset that starts with the zstd magic is stored byte for byte.
/// The store decodes by the declared encoding, never by the content.
#[test]
fn identity_is_not_sniffed() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    let bytes = zst(b"looks compressed");
    let src = Bytes::new("https://example.invalid/x", bytes.clone());
    let held = store
        .ensure(&variant(Encoding::Identity, &bytes), &src, &never)
        .unwrap();
    let f = held.file(FILE_TOKEN).unwrap();
    assert_eq!(std::fs::read(held.path_of(f)).unwrap(), bytes);
}

/// An asset declared `zstd` whose bytes are plain fails, and the error names
/// the asset's url and encoding.
#[test]
fn encoding_mismatch_is_clear() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    let url = "https://example.invalid/releases/tool-linux.zst";
    let bytes = b"#!/bin/sh\nplain, not zstd\n".to_vec();
    let src = Bytes::new(url, bytes.clone());
    let err = store
        .ensure(&variant(Encoding::Zstd, &bytes), &src, &never)
        .unwrap_err();
    let msg = format!("{err:#}");
    assert!(msg.starts_with(&format!("asset {url} (zstd): ")), "{msg}");
    assert!(msg.contains("decode as zstd"), "{msg}");
    assert!(on_disk(&store, &variant(Encoding::Zstd, &bytes).key()).is_empty());
}

/// `executable: true` gives mode 0555, and the default gives 0444. Directories
/// are 0555. A change of `executable` changes the store key.
#[test]
fn executable_asset_mode() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    let bytes = b"#!/bin/sh\n".to_vec();
    let src = Bytes::new("u", bytes.clone());
    let plain = variant(Encoding::Identity, &bytes);
    let exec = Variant {
        executable: true,
        ..plain
    };
    assert_ne!(plain.key(), exec.key());
    for (v, want) in [(plain, 0o444), (exec, 0o555)] {
        let held = store.ensure(&v, &src, &never).unwrap();
        let f = held.file(FILE_TOKEN).unwrap();
        assert_eq!(f.executable, v.executable);
        assert_eq!(mode(&held.path_of(f)), want);
        assert_eq!(mode(held.dir()), 0o555);
    }

    let tar = tar_of(TREE);
    let held = store
        .ensure(
            &variant(Encoding::Tar, &tar),
            &Bytes::new("t", tar.clone()),
            &never,
        )
        .unwrap();
    assert_eq!(mode(&held.dir().join("bin/tool")), 0o555);
    assert_eq!(mode(&held.dir().join("lib/a.star")), 0o444);
    for dir in ["", "bin", "lib", "lib/sub"] {
        assert_eq!(mode(&held.dir().join(dir)), 0o555, "{dir:?}");
    }
}

/// A zstd size bomb with a wrong checksum fails on the checksum, before the
/// decoder runs. With the right checksum, it fails on the decoder's limit.
#[test]
fn checksum_before_decode() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let limits = StoreLimits {
        decode: Limits {
            max_bytes: 1 << 20,
            max_entries: MAX_ASSET_ENTRIES,
        },
        ..StoreLimits::default()
    };
    let store = store_in(tmp.path()).with_limits(limits);
    let bomb = zst(&vec![0u8; 8 << 20]);
    let src = Bytes::new("bomb", bomb.clone());

    let wrong = Variant {
        checksum: Checksum::from_digest([9; 32]),
        ..variant(Encoding::Zstd, &bomb)
    };
    let err = store.ensure(&wrong, &src, &never).unwrap_err();
    let mismatch = chain_has::<ChecksumMismatch>(&err).expect("a checksum mismatch");
    assert_eq!(mismatch.actual, Checksum::from_digest(sha(&bomb)));
    assert!(
        chain_has::<LimitExceeded>(&err).is_none(),
        "decoded: {err:#}"
    );

    let right = variant(Encoding::Zstd, &bomb);
    let err = store.ensure(&right, &src, &never).unwrap_err();
    assert_eq!(
        chain_has::<LimitExceeded>(&err),
        Some(&LimitExceeded::Bytes(1 << 20))
    );
}

/// Writes one chunk, sets the cancel flag as a user's ctrl-c would, then tries
/// to write more.
struct CancelsMidway<'f> {
    flag: &'f AtomicBool,
}

impl Source for CancelsMidway<'_> {
    fn describe(&self) -> String {
        "cancelled".to_owned()
    }

    fn fetch(
        &self,
        out: &mut (dyn Write + Send),
        _cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()> {
        out.write_all(&[1; 4096])?;
        out.flush()?;
        self.flag.store(true, Ordering::SeqCst);
        out.write_all(&[2; 4096])?;
        Ok(())
    }
}

/// The three failures `failed_build_leaves_nothing` and
/// `only_verified_build_writes_store` run: each must leave nothing of its
/// key, no `.ready` and no temp.
fn assert_failures_leave_nothing() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());

    let bytes = b"payload".to_vec();
    let mismatch = Variant {
        checksum: Checksum::from_digest([1; 32]),
        ..variant(Encoding::Identity, &bytes)
    };
    let err = store
        .ensure(&mismatch, &Bytes::new("m", bytes.clone()), &never)
        .unwrap_err();
    assert!(chain_has::<ChecksumMismatch>(&err).is_some(), "{err:#}");
    assert_eq!(on_disk(&store, &mismatch.key()), Vec::<String>::new());

    let garbage = b"not a tar at all, but long enough to be read".repeat(20);
    let bad_tar = variant(Encoding::TarGzip, &garbage);
    store
        .ensure(&bad_tar, &Bytes::new("d", garbage.clone()), &never)
        .unwrap_err();
    assert_eq!(on_disk(&store, &bad_tar.key()), Vec::<String>::new());

    let flag = AtomicBool::new(false);
    let cancelled = || flag.load(Ordering::SeqCst);
    let v = variant(Encoding::Identity, &[1; 8192]);
    let err = store
        .ensure(&v, &CancelsMidway { flag: &flag }, &cancelled)
        .unwrap_err();
    assert!(chain_has::<CancelledError>(&err).is_some(), "{err:#}");
    assert_eq!(on_disk(&store, &v.key()), Vec::<String>::new());
}

/// A checksum mismatch, a decode failure and a cancellation mid-download
/// each leave no stored asset and no temp file.
#[test]
fn failed_build_leaves_nothing() {
    assert_failures_leave_nothing();
}

/// The failures leave no entry and no `.ready`. Only the end of a verified
/// build writes a `.ready`.
#[test]
fn only_verified_build_writes_store() {
    assert_failures_leave_nothing();
    let src = include_str!("../store.rs");
    let code = src.split("#[cfg(test)]").next().unwrap();
    assert_eq!(
        code.matches("publish_ready(").count(),
        2,
        "`publish_ready` is defined once and called once, at the end of `build`"
    );
    assert_eq!(
        code.matches("sidecar(key, READY)").count(),
        5,
        "a new use of the `.ready` path: if it writes, it must be `publish_ready`"
    );
    let build = code
        .split("fn build(")
        .nth(1)
        .and_then(|s| s.split("\n    fn ").next())
        .unwrap();
    let verified = build.find("ChecksumMismatch").unwrap();
    let decoded = build.find("archive::decode(").unwrap();
    let published = build.find("self.publish_ready(key)").unwrap();
    assert!(verified < decoded && decoded < published);
}

/// An endless body, cut off at the cap mid-stream.
struct Endless {
    accepted: AtomicUsize,
}

impl Source for Endless {
    fn describe(&self) -> String {
        "endless".to_owned()
    }

    fn fetch(
        &self,
        out: &mut (dyn Write + Send),
        _cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()> {
        let chunk = [0u8; 16 << 10];
        loop {
            out.write_all(&chunk)?;
            self.accepted.fetch_add(chunk.len(), Ordering::SeqCst);
        }
    }
}

/// An endless `identity` body is cut off at the cap, mid-stream.
#[test]
fn fetched_bytes_capped() {
    assert_eq!(StoreLimits::default().download_bytes, 2 << 30);
    let tmp = hcore::fsutil::tempdir().unwrap();
    let cap = 1 << 20;
    let store = store_in(tmp.path()).with_limits(StoreLimits {
        download_bytes: cap,
        ..StoreLimits::default()
    });
    let src = Endless {
        accepted: AtomicUsize::new(0),
    };
    let v = variant(Encoding::Identity, b"whatever");
    let err = store.ensure(&v, &src, &never).unwrap_err();
    assert_eq!(
        chain_has::<DownloadTooLarge>(&err),
        Some(&DownloadTooLarge { cap })
    );
    assert_eq!(src.accepted.load(Ordering::SeqCst) as u64, cap);
    assert_eq!(on_disk(&store, &v.key()), Vec::<String>::new());
}

/// Records how many fetches overlap.
struct Overlap<'c> {
    data: Vec<u8>,
    now: &'c AtomicUsize,
    peak: &'c AtomicUsize,
}

impl Source for Overlap<'_> {
    fn describe(&self) -> String {
        "overlap".to_owned()
    }

    fn fetch(
        &self,
        out: &mut (dyn Write + Send),
        _cancelled: &(dyn Fn() -> bool + Sync),
    ) -> anyhow::Result<()> {
        let n = self.now.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak.fetch_max(n, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(40));
        self.now.fetch_sub(1, Ordering::SeqCst);
        out.write_all(&self.data)?;
        Ok(())
    }
}

/// 10,001 entries in one asset, or more bytes than the limit, are refused.
/// At most 8 downloads run at once, counted over the fetches at start-up and
/// the lazy ones (here two stores with one gate). The limit on the number of
/// assets in a manifest is in the manifest parser, not here.
#[test]
fn asset_count_and_concurrency() {
    assert_eq!(DownloadGate::global().capacity(), 8);
    assert_eq!(
        StoreLimits::default().decode,
        Limits {
            max_bytes: 2 << 30,
            max_entries: 10_000
        }
    );
    let tmp = hcore::fsutil::tempdir().unwrap();

    let names: Vec<String> = (0..10_001).map(|i| format!("f{i:05}")).collect();
    let entries: Vec<Entry<'_>> = names
        .iter()
        .map(|n| (n.as_str(), Some(&[][..]), 0o644))
        .collect();
    let many = tar_of(&entries);
    let err = store_in(tmp.path())
        .ensure(
            &variant(Encoding::Tar, &many),
            &Bytes::new("many", many.clone()),
            &never,
        )
        .unwrap_err();
    assert_eq!(
        chain_has::<LimitExceeded>(&err),
        Some(&LimitExceeded::Entries(10_000))
    );

    let gate = Arc::new(DownloadGate::new(MAX_CONCURRENT_DOWNLOADS));
    let startup = store_in(tmp.path()).with_gate(Arc::clone(&gate));
    let lazy = store_in(tmp.path()).with_gate(gate);
    let (now, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
    std::thread::scope(|s| {
        for i in 0..24u32 {
            let store = if i % 2 == 0 { &startup } else { &lazy };
            let (now, peak) = (&now, &peak);
            s.spawn(move || {
                let data = format!("asset {i}").into_bytes();
                let v = variant(Encoding::Identity, &data);
                store
                    .ensure(&v, &Overlap { data, now, peak }, &never)
                    .unwrap();
            });
        }
    });
    let peak = peak.load(Ordering::SeqCst);
    assert!(peak <= 8, "{peak} downloads at once");
    assert!(
        peak > 1,
        "the fetches never overlapped: the test proves nothing"
    );
}

/// Two names (two plugins, or two urls) whose variants share `(encoding,
/// executable, checksum)` fetch once and share one stored asset.
#[test]
fn same_bytes_two_names_stored_once() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    let bytes = zst(b"shared");
    let a = Bytes::new("https://a.invalid/one/tool.zst", bytes.clone());
    let b = Bytes::new("https://b.invalid/two/other.zst", bytes.clone());
    let v = variant(Encoding::Zstd, &bytes);
    let ha = store.ensure(&v, &a, &never).unwrap();
    let hb = store.ensure(&v, &b, &never).unwrap();
    assert_eq!((a.fetches(), b.fetches()), (1, 0));
    assert_eq!(ha.dir(), hb.dir());
    let entries = std::fs::read_dir(store.layout_dir())
        .unwrap()
        .filter(|e| e.as_ref().unwrap().path().is_dir())
        .count();
    assert_eq!(entries, 1);
}

/// Two engines with their own file descriptors resolving one key produce one
/// stored asset, fetched once.
#[test]
fn concurrent_build_one_asset() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let (now, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let data = b"one asset".to_vec();
    let src = Overlap {
        data: data.clone(),
        now: &now,
        peak: &peak,
    };
    let v = variant(Encoding::Identity, &data);
    let engines = [store_in(tmp.path()), store_in(tmp.path())];
    let barrier = Barrier::new(2);
    let dirs: Vec<PathBuf> = std::thread::scope(|s| {
        let handles: Vec<_> = engines
            .iter()
            .map(|store| {
                let (src, barrier) = (&src, &barrier);
                s.spawn(move || {
                    barrier.wait();
                    store.ensure(&v, src, &never).unwrap().dir().to_path_buf()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(dirs[0], dirs[1]);
    assert_eq!(peak.load(Ordering::SeqCst), 1, "fetched twice");
}

/// Run `body` while `key2`'s build is blocked mid-download, then let the
/// build finish and check it did.
fn with_blocked_build(store: &Store, body: impl FnOnce(&StoreKey)) {
    let data = b"key two, built slowly".repeat(64);
    let v2 = variant(Encoding::Identity, &data);
    let src = Gated::new(data);
    std::thread::scope(|s| {
        let building = s.spawn(|| store.ensure(&v2, &src, &never).map(|h| h.key()));
        src.started.wait();
        body(&v2.key());
        src.release.wait();
        assert_eq!(building.join().unwrap().unwrap(), v2.key());
    });
}

/// A second caller of an entry that is being built stops waiting once the entry
/// is ready, although the builder then holds it and the exclusive lock stays
/// taken.
#[test]
fn waiting_for_a_build_ends_while_its_builder_holds_it() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    let data = b"shared by two plugins".to_vec();
    let v = variant(Encoding::Identity, &data);
    let src = Gated::new(data);
    let (waits, tries) = (std::sync::Once::new(), AtomicUsize::new(0));
    // Called after each try for the lock. The first call lets the build go on.
    let give_up = || {
        waits.call_once(|| {
            src.release.wait();
        });
        tries.fetch_add(1, Ordering::SeqCst) > 50
    };
    std::thread::scope(|s| {
        let builder = s.spawn(|| store.ensure(&v, &src, &never));
        src.started.wait();
        let waiter = store.ensure(&v, &Bytes::new("unused", ""), &give_up);
        let built = builder.join().unwrap().unwrap();
        assert_eq!(waiter.expect("holds it too").dir(), built.dir());
    });
}

/// Resolving key 1 does not touch key 2's staging directory while key 2 is
/// being built. Neither does a `gc` that would remove it otherwise.
#[test]
fn temps_swept_only_under_lock() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    with_blocked_build(&store, |key2| {
        let staging = store.sidecar(key2, STAGING);
        let download = staging.join("download");
        assert!(download.is_file());
        let before = std::fs::read(&download).unwrap();

        let data = b"key one".to_vec();
        store
            .ensure(
                &variant(Encoding::Identity, &data),
                &Bytes::new("k1", data),
                &never,
            )
            .unwrap();
        let report = store
            .gc(&HashSet::new(), SystemTime::now() + 365 * DAY)
            .unwrap();
        assert!(!report.removed.contains(key2));
        assert_eq!(std::fs::read(&download).unwrap(), before);
    });
    assert!(
        !store
            .sidecar(&variant(Encoding::Identity, b"x").key(), STAGING)
            .exists()
    );
}

/// `gc` and `force` skip a start-up asset held for the plugin's life, and a
/// lazy asset held after its first fetch. Once released, both are removed.
#[test]
fn held_assets_survive_gc_and_force() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    let now = SystemTime::now();
    let (sa, la) = (b"start-up".to_vec(), b"lazy".to_vec());
    let (vs, vl) = (
        variant(Encoding::Identity, &sa),
        variant(Encoding::Identity, &la),
    );
    let startup = store
        .ensure(&vs, &Bytes::new("s", sa.clone()), &never)
        .unwrap();
    let lazy = store
        .ensure(&vl, &Bytes::new("l", la.clone()), &never)
        .unwrap();
    for key in [vs.key(), vl.key()] {
        age(&store.sidecar(&key, READY), 60 * DAY, now);
    }

    let mut want: Vec<Skipped> = [vs.key(), vl.key()]
        .into_iter()
        .map(|key| Skipped {
            key,
            holder: Holder::ThisProcess,
        })
        .collect();
    want.sort_by_key(|s| s.key);
    let gc = store.gc(&HashSet::new(), now).unwrap();
    assert_eq!(
        gc,
        Removal {
            removed: vec![],
            skipped: want.clone()
        }
    );
    let forced = store.force([vs.key(), vl.key()]).unwrap();
    let mut skipped = forced.skipped.clone();
    skipped.sort_by_key(|s| s.key);
    assert_eq!((forced.removed.len(), skipped), (0, want));
    assert!(startup.dir().is_dir() && lazy.dir().is_dir());

    drop(startup);
    drop(lazy);
    let gc = store.gc(&HashSet::new(), now).unwrap();
    assert_eq!(gc.removed.len(), 2);
    assert!(gc.skipped.is_empty());
    assert!(on_disk(&store, &vs.key()).is_empty() && on_disk(&store, &vl.key()).is_empty());

    drop(store.ensure(&vs, &Bytes::new("s", sa), &never).unwrap());
    assert_eq!(store.force([vs.key()]).unwrap().removed, vec![vs.key()]);
    assert!(on_disk(&store, &vs.key()).is_empty());
}

/// `gc` keeps referenced assets and recently used ones. It removes old
/// unreferenced assets and incomplete ones. A second use within a day writes
/// nothing, and a later one refreshes the use time.
#[test]
fn gc_policy() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let now = SystemTime::now();
    let store = store_in(tmp.path()).with_clock(Arc::new(move || now));
    let build = |data: &[u8]| {
        let v = variant(Encoding::Identity, data);
        drop(
            store
                .ensure(&v, &Bytes::new("x", data.to_vec()), &never)
                .unwrap(),
        );
        v.key()
    };
    let (referenced, recent, old, incomplete) = (
        build(b"ref"),
        build(b"recent"),
        build(b"old"),
        build(b"partial"),
    );
    age(&store.sidecar(&referenced, READY), 90 * DAY, now);
    age(&store.sidecar(&recent, READY), 29 * DAY, now);
    age(&store.sidecar(&old, READY), 31 * DAY, now);
    std::fs::remove_file(store.sidecar(&incomplete, READY)).unwrap();

    let report = store.gc(&HashSet::from([referenced]), now).unwrap();
    let mut want = vec![old, incomplete];
    want.sort();
    assert_eq!(
        report,
        Removal {
            removed: want,
            skipped: vec![]
        }
    );
    assert!(store.entry_dir(&referenced).is_dir() && store.entry_dir(&recent).is_dir());
    assert!(on_disk(&store, &old).is_empty() && on_disk(&store, &incomplete).is_empty());

    let ready = store.sidecar(&recent, READY);
    let v = variant(Encoding::Identity, b"recent");
    age(&ready, Duration::from_secs(3600), now);
    let before = mtime(&ready);
    drop(store.hold(&v, &never).unwrap().unwrap());
    assert_eq!(mtime(&ready), before, "a use within a day wrote");
    age(&ready, 2 * DAY, now);
    drop(store.hold(&v, &never).unwrap().unwrap());
    assert_eq!(mtime(&ready), now, "an old entry's use was not recorded");
}

/// A stored asset without `.ready` is never used: it is rebuilt, and what a
/// crashed build left (an entry, a staging directory) is swept first.
#[test]
fn incomplete_asset_ignored() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    let data = b"asset".to_vec();
    let v = variant(Encoding::Identity, &data);
    let src = Bytes::new("u", data.clone());
    drop(store.ensure(&v, &src, &never).unwrap());
    std::fs::remove_file(store.sidecar(&v.key(), READY)).unwrap();
    let junk = store.sidecar(&v.key(), STAGING).join("download");
    std::fs::create_dir_all(junk.parent().unwrap()).unwrap();
    std::fs::write(&junk, b"half a download").unwrap();

    assert!(store.hold(&v, &never).unwrap().is_none());
    let held = store.ensure(&v, &src, &never).unwrap();
    assert_eq!(src.fetches(), 2);
    assert_eq!(
        std::fs::read(held.path_of(held.file(FILE_TOKEN).unwrap())).unwrap(),
        data
    );
    assert!(!junk.exists());
}

/// A power cut during a build can leave a file that is short or empty, with no
/// `.ready`. Such an entry is not used: it is built again.
#[test]
fn entry_cut_short_is_built_again() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    let data = b"the whole library".to_vec();
    let v = variant(Encoding::Identity, &data);
    let src = Bytes::new("u", data.clone());
    drop(store.ensure(&v, &src, &never).unwrap());
    let file = store.entry_dir(&v.key()).join(FILE_TOKEN);
    for (rebuilds, left) in [&data[..4], &[]].into_iter().enumerate() {
        set_mode(&file, 0o644).unwrap();
        std::fs::write(&file, left).unwrap();
        std::fs::remove_file(store.sidecar(&v.key(), READY)).unwrap();

        drop(store.ensure(&v, &src, &never).unwrap());
        assert_eq!(src.fetches(), rebuilds + 2);
        assert_eq!(std::fs::read(&file).unwrap(), data);
    }
}

/// Each flush: its path in the layout directory, how far it went, and which
/// parts of the entry were on disk at that moment.
type Flushes = Arc<Mutex<Vec<(String, Flush, Vec<String>)>>>;

/// `store` with a flusher that also records what it flushes, `key` as `K`.
fn recording(mut store: Store, key: StoreKey) -> (Store, Flushes) {
    let flushes = Arc::new(Mutex::new(Vec::new()));
    let (plain, log) = (store.clone(), flushes.clone());
    store.flusher = Arc::new(move |path, how| {
        let rel = path.strip_prefix(plain.layout_dir()).unwrap();
        let rel = rel.to_string_lossy().replace(&key.dir_name(), "K");
        log.lock().unwrap().push((rel, how, on_disk(&plain, &key)));
        flush(path, how)
    });
    (store, flushes)
}

/// Each file is flushed once, with its final name and mode, then each
/// directory and `.files`, then the disk's cache, all before `.ready` is
/// there. Using the entry flushes nothing.
#[test]
fn entry_is_flushed_before_ready() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let tar = tar_of(TREE);
    let v = variant(Encoding::Tar, &tar);
    let key = v.key();
    let (store, flushes) = recording(store_in(tmp.path()), key);
    let src = Bytes::new("t", tar);
    drop(store.ensure(&v, &src, &never).unwrap());

    let whole = [
        key.dir_name(),
        format!("{}{FILES}", key.dir_name()),
        format!("{}{LOCK}", key.dir_name()),
    ];
    let mut said = Vec::new();
    for (path, how, there) in flushes.lock().unwrap().drain(..) {
        assert_eq!(there, whole, "at the flush of {path:?}");
        said.push((path, how));
    }
    let want = [
        "K/README",
        "K/bin/tool",
        "K/lib/a.star",
        "K/lib/sub/b.txt",
        "K/bin",
        "K/lib",
        "K/lib/sub",
        "K",
        "K.files",
    ];
    let mut want: Vec<_> = want.map(|p| (p.to_owned(), Flush::ToDisk)).into();
    want.push((String::new(), Flush::WholeCache));
    assert_eq!(said, want);

    drop(store.ensure(&v, &src, &never).unwrap());
    drop(store.hold(&v, &never).unwrap().unwrap());
    assert_eq!(flushes.lock().unwrap().len(), 0, "a warm start flushed");
}

/// `.ready` is gone from the disk before anything else of an entry is removed.
#[test]
fn ready_is_removed_on_disk_first() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let data = b"removed".to_vec();
    let v = variant(Encoding::Identity, &data);
    let key = v.key();
    let (store, flushes) = recording(store_in(tmp.path()), key);
    drop(store.ensure(&v, &Bytes::new("u", data), &never).unwrap());
    flushes.lock().unwrap().clear();

    assert_eq!(store.force([key]).unwrap().removed, [key]);
    let there = [
        key.dir_name(),
        format!("{}{FILES}", key.dir_name()),
        format!("{}{LOCK}", key.dir_name()),
    ];
    assert_eq!(
        *flushes.lock().unwrap(),
        [(String::new(), Flush::WholeCache, there.into())]
    );
}

/// When a flush fails, the build fails and leaves nothing of the entry.
#[test]
fn failed_flush_fails_the_build() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let mut store = store_in(tmp.path());
    store.flusher = Arc::new(|path, _| match path.ends_with(FILE_TOKEN) {
        true => Err(std::io::Error::other("the disk is gone")),
        false => Ok(()),
    });
    let data = b"unflushed".to_vec();
    let v = variant(Encoding::Identity, &data);
    let err = store
        .ensure(&v, &Bytes::new("u", data), &never)
        .unwrap_err();
    assert!(
        format!("{err:#}").ends_with("to disk: the disk is gone"),
        "{err:#}"
    );
    assert_eq!(on_disk(&store, &v.key()), Vec::<String>::new());
}

/// `force` names each stored asset it skipped and its holder: this process,
/// or the process building it.
#[test]
fn force_reports_held_assets() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    let data = b"held".to_vec();
    let v = variant(Encoding::Identity, &data);
    let held = store.ensure(&v, &Bytes::new("h", data), &never).unwrap();
    let report = store.force([v.key()]).unwrap();
    let skipped = Skipped {
        key: v.key(),
        holder: Holder::ThisProcess,
    };
    assert_eq!(
        report,
        Removal {
            removed: vec![],
            skipped: vec![skipped]
        }
    );
    assert_eq!(
        skipped.to_string(),
        format!("{}: skipped, held by this process", v.key())
    );
    drop(held);

    with_blocked_build(&store, |key2| {
        let report = store.force([*key2]).unwrap();
        let building = Skipped {
            key: *key2,
            holder: Holder::Builder {
                pid: Some(std::process::id()),
            },
        };
        assert_eq!(report.skipped, vec![building]);
        assert!(
            building
                .to_string()
                .ends_with(&format!("being built by process {}", std::process::id()))
        );
    });
}

/// A `<key>.files` with an unknown format version, or a store under another
/// `STORE_LAYOUT_VERSION`, is not ready and is rebuilt. No key changes.
#[test]
fn files_list_versioned() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    let data = b"versioned".to_vec();
    let v = variant(Encoding::Identity, &data);
    let src = Bytes::new("u", data);
    drop(store.ensure(&v, &src, &never).unwrap());

    let list = store.sidecar(&v.key(), FILES);
    let text = std::fs::read_to_string(&list).unwrap();
    std::fs::write(&list, text.replace("files 1", "files 2")).unwrap();
    assert!(store.hold(&v, &never).unwrap().is_none());
    drop(store.ensure(&v, &src, &never).unwrap());
    assert_eq!(src.fetches(), 2);
    assert_eq!(std::fs::read_to_string(&list).unwrap(), text);

    // The same entry under another layout's directory is not this store's.
    let other = tmp.path().join("store").join("v0");
    std::fs::rename(store.layout_dir(), &other).unwrap();
    let held = store.ensure(&v, &src, &never).unwrap();
    assert_eq!(src.fetches(), 3);
    assert_eq!(held.key(), v.key());
    assert!(
        other.join(v.key().dir_name()).is_dir(),
        "another layout's store was touched"
    );
    assert_eq!(STORE_LAYOUT_VERSION, 1);
    assert!(store.layout_dir().ends_with("v1"));
}

/// `<key>.files` lists every regular file with its sha256 and exec bit, for
/// archive and file assets alike.
#[test]
fn asset_file_list_recorded() {
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    let tar = tar_of(TREE);
    let v = variant(Encoding::Tar, &tar);
    drop(store.ensure(&v, &Bytes::new("t", tar), &never).unwrap());
    let line =
        |data: &[u8], x: char, path: &str| format!("{}\t{x}\t{path}\n", hex::encode(sha(data)));
    let want = [
        format!("{FILES_HEADER}\n"),
        line(b"readme\n", '-', "README"),
        line(b"#!/bin/sh\necho hi\n", 'x', "bin/tool"),
        line(b"def a(): pass\n", '-', "lib/a.star"),
        line(b"b\n", '-', "lib/sub/b.txt"),
    ]
    .concat();
    assert_eq!(
        std::fs::read_to_string(store.sidecar(&v.key(), FILES)).unwrap(),
        want
    );

    let data = b"one file".to_vec();
    let v = Variant {
        executable: true,
        ..variant(Encoding::Gzip, &gz(&data))
    };
    drop(
        store
            .ensure(&v, &Bytes::new("g", gz(&data)), &never)
            .unwrap(),
    );
    assert_eq!(
        std::fs::read_to_string(store.sidecar(&v.key(), FILES)).unwrap(),
        format!("{FILES_HEADER}\n{}", line(&data, 'x', FILE_TOKEN))
    );
}

/// For each decoder family, `<key>.files` of a fixture (every path, digest and
/// exec bit) matches a golden digest recorded under that family's unpack
/// version. A failure here means that a change altered what stored assets hold:
/// bump that family's `*_UNPACK_VERSION`, then update the digest and the
/// version below.
#[test]
fn unpack_version_golden() {
    let payload = b"golden payload\n".repeat(64);
    let tree: &[Entry<'_>] = &[
        ("bin/tool", Some(b"#!/bin/sh\n"), 0o750),
        ("lib/x.star", Some(b"x = 1\n"), 0o600),
        ("lib/", None, 0o700),
        ("lib/deep/y", Some(b""), 0o666),
        ("Z", Some(b"z"), 0o4755),
    ];
    let golden: [(Decoder, Encoding, u32, &str); 4] = [
        // The two file decoders give the same one-file list, and the two
        // archive decoders the same tree. Modes are normalized: `0o4755`
        // becomes an exec bit. The entry of the `lib/` directory is not
        // recorded, because only files are.
        (
            Decoder::Zstd,
            Encoding::Zstd,
            1,
            "6aee0359fe17a13310eaaf9e3ba5a22a7aa852865702d2577edf673e714098cf",
        ),
        (
            Decoder::Gzip,
            Encoding::Gzip,
            1,
            "6aee0359fe17a13310eaaf9e3ba5a22a7aa852865702d2577edf673e714098cf",
        ),
        (
            Decoder::Tar,
            Encoding::Tar,
            1,
            "5c6f20522be606b51970fa5b9e7e1aaec210233efad3c5b6b1a7615c7e565b01",
        ),
        (
            Decoder::Zip,
            Encoding::Zip,
            1,
            "5c6f20522be606b51970fa5b9e7e1aaec210233efad3c5b6b1a7615c7e565b01",
        ),
    ];
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    let mut moved = Vec::new();
    for (decoder, encoding, version, want) in golden {
        let bytes = encode(encoding, &payload, tree);
        let v = variant(encoding, &bytes);
        drop(store.ensure(&v, &Bytes::new("g", bytes), &never).unwrap());
        let list = std::fs::read(store.sidecar(&v.key(), FILES)).unwrap();
        let got = hex::encode(sha(&list));
        let current = unpack_version(decoder);
        if (current, got.as_str()) != (version, want) {
            moved.push(format!(
                "{decoder:?}: pinned {want} at version {version}, got {got} at version {current}"
            ));
        }
    }
    assert!(
        moved.is_empty(),
        "what a stored asset holds changed: bump the family's unpack version and re-pin \
         its digest and version here\n{}",
        moved.join("\n")
    );
}

/// The store refuses each kind of path collision within one archive asset, with
/// the same typed violation on Linux and macOS.
#[test]
fn tree_collisions_refused() {
    let f = Some(&b"x"[..]);
    let cases: &[(&str, Vec<u8>)] = &[
        (
            "case",
            tar_of(&[("A.star", f, 0o644), ("a.star", f, 0o644)]),
        ),
        (
            "parent",
            tar_of(&[("Lib/a", f, 0o644), ("lib/b", f, 0o644)]),
        ),
        (
            "file vs dir",
            tar_of(&[("lib", f, 0o644), ("LIB/x", f, 0o644)]),
        ),
        (
            "nfc/nfd",
            tar_of(&[("\u{e9}", f, 0o644), ("e\u{301}", f, 0o644)]),
        ),
        (
            "nfc/nfd zip",
            zip_of(&[("caf\u{e9}", f, 0o644), ("cafe\u{301}", f, 0o644)]),
        ),
        ("kelvin", tar_of(&[("\u{212a}", f, 0o644), ("k", f, 0o644)])),
        ("sharp s", tar_of(&[("\u{df}", f, 0o644), ("ss", f, 0o644)])),
        (
            "final sigma",
            tar_of(&[("\u{3c2}", f, 0o644), ("\u{3c3}", f, 0o644)]),
        ),
        (
            "dotted I",
            tar_of(&[("\u{130}", f, 0o644), ("i\u{307}", f, 0o644)]),
        ),
    ];
    let tmp = hcore::fsutil::tempdir().unwrap();
    let store = store_in(tmp.path());
    for (name, bytes) in cases {
        let encoding = if name.ends_with("zip") {
            Encoding::Zip
        } else {
            Encoding::Tar
        };
        let v = variant(encoding, bytes);
        let err = store
            .ensure(&v, &Bytes::new(name, bytes.clone()), &never)
            .unwrap_err();
        assert!(
            matches!(
                chain_has::<TreeViolation>(&err),
                Some(TreeViolation::Collision { .. })
            ),
            "{name}: {err:#}"
        );
        assert!(on_disk(&store, &v.key()).is_empty(), "{name}");
    }
}
