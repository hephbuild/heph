//! The hashes of a `cache.remote = "hashout"` target's output, stored without
//! its files as one small object under its `(address, hashin)`: in the local
//! cache, and on the writable remotes (D3, D5).
//!
//! The object is optional (I9). Whatever is wrong with one, a reader has no
//! object and the target is resolved, and a writer that fails logs it. Only a
//! run writes one (E6): what it holds is never copied from an object read.
//!
//! **Format.** A change to the layout below, or to how a hashout is computed or
//! files are packed, renames the object ([`HASHES_V1`], D4): two versions
//! sharing a bucket must not read each other's.

use crate::engine::Engine;
use crate::engine::driver::targetdef::TargetDef;
use crate::engine::local_cache::NotFoundError;
use crate::engine::remote_cache::NoHashes;
use crate::engine::request_state::RequestState;
use anyhow::Context as _;
use borsh::{BorshDeserialize, BorshSerialize};
use hmodel::htaddr::Addr;
use hplugin::eresult::{ArtifactMeta, MetaKind};
use std::collections::BTreeSet;
use std::io::Read as _;
use std::sync::Arc;

/// The object's name, beside a revision's manifest in both caches. No blob can
/// have it: theirs start with their type and `_`.
pub(crate) const HASHES_V1: &str = "hashes-v1";

/// The object's own version. The name decides what a reader opens; this is
/// what it checks once open.
const VERSION: u32 = 1;

/// The largest object written or read: some thousands of output groups.
const MAX_BYTES: usize = 1024 * 1024;

#[derive(BorshSerialize, BorshDeserialize)]
struct Object {
    version: u32,
    target: String,
    hashin: String,
    /// Strictly ascending, so one set of hashes has one encoding.
    entries: Vec<Entry>,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, BorshSerialize, BorshDeserialize)]
struct Entry {
    /// [`OUTPUT`] or [`SUPPORT`].
    kind: u8,
    group: String,
    hashout: String,
}

const OUTPUT: u8 = 0;
const SUPPORT: u8 = 1;

/// The object holding `metas`, what a run of `def` under `hashin` produced.
/// An error for a result no object can stand for (see [`check`]).
fn encode(def: &TargetDef, hashin: &str, metas: &[ArtifactMeta]) -> anyhow::Result<Vec<u8>> {
    let mut entries = metas
        .iter()
        .map(|m| {
            let kind = match m.kind {
                MetaKind::Output => OUTPUT,
                MetaKind::Support => SUPPORT,
                MetaKind::Opaque => anyhow::bail!("an artifact of unknown group and kind"),
            };
            Ok(Entry {
                kind,
                group: m.group.clone(),
                hashout: m.hashout.clone(),
            })
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    entries.sort_unstable();
    check(def, &entries)?;
    let bytes = borsh::to_vec(&Object {
        version: VERSION,
        target: def.addr.format(),
        hashin: hashin.to_owned(),
        entries,
    })
    .context("serialize the output hashes")?;
    anyhow::ensure!(bytes.len() <= MAX_BYTES, "{} bytes", bytes.len());
    Ok(bytes)
}

/// The entries of `bytes`, if it is exactly an object [`encode`] writes for
/// `def` under `hashin`.
fn decode(def: &TargetDef, hashin: &str, bytes: &[u8]) -> anyhow::Result<Arc<[ArtifactMeta]>> {
    anyhow::ensure!(bytes.len() <= MAX_BYTES, "{} bytes", bytes.len());
    // Refuses trailing bytes too.
    let object: Object = borsh::from_slice(bytes).context("deserialize the output hashes")?;
    anyhow::ensure!(object.version == VERSION, "version {}", object.version);
    let target = def.addr.format();
    anyhow::ensure!(object.target == target, "made for {}", object.target);
    anyhow::ensure!(object.hashin == hashin, "made for {}", object.hashin);
    check(def, &object.entries)?;
    object
        .entries
        .into_iter()
        .map(|e| match e.kind {
            OUTPUT => Ok(ArtifactMeta::output(e.hashout, e.group)),
            SUPPORT => Ok(ArtifactMeta::support(e.hashout, e.group)),
            kind => anyhow::bail!("unknown kind {kind}"),
        })
        .collect()
}

/// What holds of every object, written or read: no entry twice, an output for
/// each group `def` declares and for no other, and a hash in each.
///
/// So a target with no output, or one that skips a declared group, publishes
/// nothing and is resolved, as with `cache.remote = False`.
fn check(def: &TargetDef, entries: &[Entry]) -> anyhow::Result<()> {
    anyhow::ensure!(!entries.is_empty(), "no entries");
    anyhow::ensure!(
        entries.is_sorted_by(|a, b| a < b),
        "entries out of order, or one twice"
    );
    anyhow::ensure!(
        entries.iter().all(|e| !e.hashout.is_empty()),
        "an entry without a hash"
    );
    let declared: BTreeSet<&str> = def.outputs.iter().map(|o| o.group.as_str()).collect();
    let found: BTreeSet<&str> = entries
        .iter()
        .filter(|e| e.kind == OUTPUT)
        .map(|e| e.group.as_str())
        .collect();
    anyhow::ensure!(
        found == declared,
        "outputs of {found:?}, where the target declares {declared:?}"
    );
    Ok(())
}

/// `metas`, what a run produced, in the order an object holds them: equal to
/// what [`Engine::published_hashes`] reads exactly when no hash differs.
pub(crate) fn in_object_order(metas: &[ArtifactMeta]) -> Arc<[ArtifactMeta]> {
    let rank = |kind| match kind {
        MetaKind::Output => OUTPUT,
        MetaKind::Support => SUPPORT,
        // In no object: it is unequal wherever it sorts.
        MetaKind::Opaque => u8::MAX,
    };
    let mut metas = metas.to_vec();
    metas.sort_unstable_by(|a, b| {
        (rank(a.kind), &a.group, &a.hashout).cmp(&(rank(b.kind), &b.group, &b.hashout))
    });
    metas.into()
}

/// Whether `bytes` is an object for `def` under `hashin`: an unusable one
/// counts as absent, so a run may replace it.
pub(crate) fn is_usable(def: &TargetDef, hashin: &str, bytes: &[u8]) -> bool {
    decode(def, hashin, bytes).is_ok()
}

/// Why a target runs rather than have its dependents keyed on published hashes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unpublished {
    /// No cache that was asked has any.
    NoneFound,
    /// Some cache could not be read, or what it holds cannot be used.
    Unreadable,
    /// No remote cache is configured to be read.
    NoReadableRemote,
}

impl Unpublished {
    /// `None` when the request ended first: nothing runs. `stored_unreadable`:
    /// the local copy is there and cannot be used.
    fn of(none: &NoHashes<'_>, stored_unreadable: bool) -> Option<Self> {
        Some(match none {
            NoHashes::Cancelled => return None,
            _ if stored_unreadable => Self::Unreadable,
            NoHashes::NoReadableCache => Self::NoReadableRemote,
            NoHashes::NotFound { unreadable, .. } if unreadable.is_empty() => Self::NoneFound,
            NoHashes::NotFound { .. } => Self::Unreadable,
        })
    }

    fn text(self) -> &'static str {
        match self {
            Self::NoneFound => "none found",
            Self::Unreadable => "unreadable",
            Self::NoReadableRemote => "no remote cache that can be read",
        }
    }
}

/// Say why `addr` runs, once per request. At debug, as what a cold run does
/// anyway: the first machine to build a target finds nothing.
fn log_unpublished(rs: &RequestState, addr: &Addr, none: &NoHashes<'_>, stored_unreadable: bool) {
    let Some(reason) = Unpublished::of(none, stored_unreadable) else {
        return;
    };
    if !rs.first_unpublished(addr) {
        return;
    }
    let (asked, unreadable) = match none {
        NoHashes::NotFound { asked, unreadable } => (asked.as_slice(), unreadable.as_slice()),
        NoHashes::Cancelled | NoHashes::NoReadableCache => (&[][..], &[][..]),
    };
    tracing::debug!(
        %addr,
        reason = reason.text(),
        asked = asked.join(", "),
        unreadable = unreadable.join(", "),
        "running it here to learn its output hashes: no published ones could be used"
    );
}

impl Engine {
    /// Publish `metas`, what a run of `def` under `hashin` just produced: the
    /// local copy is replaced, and a background upload writes the remotes that
    /// have none, or all of them when `replace` (`--force`, D5). Never fails:
    /// a failure costs other machines a run.
    ///
    /// Called under the revision's write lock, once its manifest is stored.
    pub(crate) async fn publish_hashes(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        def: &Arc<TargetDef>,
        hashin: &str,
        metas: &[ArtifactMeta],
        replace: bool,
    ) {
        let addr = &def.addr;
        let bytes = match encode(def, hashin, metas) {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::debug!(%addr, hashin, error = %format!("{e:#}"), "output hashes not published");
                return;
            }
        };
        if let Err(e) = self.store_hashes(def, hashin, bytes.clone()).await {
            tracing::warn!(%addr, error = %format!("{e:#}"), "could not store the output hashes");
        }
        self.spawn_hashes_upload(rs, def, hashin, bytes, replace);
    }

    async fn store_hashes(
        &self,
        def: &TargetDef,
        hashin: &str,
        bytes: Vec<u8>,
    ) -> anyhow::Result<()> {
        let (cache, addr, key) = (
            Arc::clone(&self.local_cache),
            def.addr.clone(),
            hashin.to_owned(),
        );
        // The local cache's writer is synchronous: off the runtime's workers.
        hcore::blocking::run(move || {
            use std::io::Write as _;
            let mut w = cache
                .writer(&addr, &key, HASHES_V1)
                .context("open the local writer")?;
            w.write_all(&bytes).context("write")?;
            w.commit().context("commit")
        })
        .await
        .with_context(|| format!("store the output hashes of {} {hashin}", def.addr))
    }

    /// The hashes published for `def` under `hashin`: from the local copy, else
    /// from the first readable remote that has a usable object, whose bytes
    /// become the local copy, and that remote's name (`None` for the local
    /// copy). `None` when there is none, whatever the reason.
    ///
    /// The caller has looked for a live local entry first. `rs` is the
    /// target's own state, and holds none of its locks: the remotes'
    /// credentials are fetched here, once the local copy did not answer. A
    /// hash-only request, which may build nothing, asks the local copy alone.
    ///
    /// These hashes were only read: nothing may run or hand out files on them
    /// unchecked (I2).
    pub(crate) async fn published_hashes(
        self: &Arc<Self>,
        rs: &Arc<RequestState>,
        def: &Arc<TargetDef>,
        hashin: &str,
    ) -> Option<(Arc<[ArtifactMeta]>, Option<Arc<str>>)> {
        let addr = &def.addr;
        let stored = self.stored_hashes(def, hashin).await;
        let stored_unreadable = stored.is_err();
        match stored {
            Ok(Some(metas)) => return Some((metas, None)),
            Ok(None) => {}
            Err(e) => {
                tracing::debug!(%addr, hashin, error = %format!("{e:#}"), "ignoring the stored output hashes");
            }
        }
        if rs.hash_only() {
            return None;
        }
        self.bootstrap_cache_credentials(rs, addr, self.remote_caches.has_readable())
            .await;
        let fetched = self
            .remote_caches
            .fetch_hashes(rs.ctoken(), addr, hashin, |bytes| {
                decode(def, hashin, bytes)
            })
            .await;
        let (metas, bytes, cache) = match fetched {
            Ok(found) => found,
            Err(none) => {
                log_unpublished(rs, addr, &none, stored_unreadable);
                return None;
            }
        };
        if let Err(e) = self.store_hashes(def, hashin, bytes).await {
            tracing::warn!(%addr, error = %format!("{e:#}"), "could not store the output hashes");
        }
        Some((metas, Some(cache.into())))
    }

    /// The local copy. `None` when there is none, an error when it cannot be
    /// used.
    async fn stored_hashes(
        &self,
        def: &Arc<TargetDef>,
        hashin: &str,
    ) -> anyhow::Result<Option<Arc<[ArtifactMeta]>>> {
        let (cache, def, key) = (
            Arc::clone(&self.local_cache),
            Arc::clone(def),
            hashin.to_owned(),
        );
        hcore::blocking::run(move || {
            let sized = match cache.reader(&def.addr, &key, HASHES_V1) {
                Ok(sized) => sized,
                Err(e) if e.is::<NotFoundError>() => return Ok(None),
                Err(e) => return Err(e).context("open the local copy"),
            };
            let mut bytes = Vec::new();
            // One byte over the limit is enough for `decode` to refuse it.
            sized
                .reader
                .take(MAX_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
                .context("read the local copy")?;
            decode(&def, &key, &bytes).map(Some)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::remote_cache::{RemoteCacheDef, RemoteCacheSet};
    use hcore::hasync::StdCancellationToken;
    use hmodel::htaddr::parse_addr;
    use hplugin::cache_backend::CacheBackend;
    use hplugin::driver::targetdef::Output;
    use std::path::Path;
    use std::sync::Mutex;

    fn def(groups: &[&str]) -> Arc<TargetDef> {
        Arc::new(TargetDef {
            addr: parse_addr("//p:t").expect("addr"),
            outputs: groups
                .iter()
                .map(|g| Output {
                    group: (*g).to_owned(),
                    paths: vec![],
                })
                .collect(),
            ..Default::default()
        })
    }

    /// What a run of `def(&["", "lib"])` produced, unsorted; `h` moves it.
    fn metas(h: &str) -> Vec<ArtifactMeta> {
        vec![
            ArtifactMeta::support("s1", ""),
            ArtifactMeta::output("l1", "lib"),
            ArtifactMeta::output(h, ""),
        ]
    }

    fn sorted(h: &str) -> Vec<ArtifactMeta> {
        vec![
            ArtifactMeta::output(h, ""),
            ArtifactMeta::output("l1", "lib"),
            ArtifactMeta::support("s1", ""),
        ]
    }

    /// D3. Every heph sharing a bucket reads these bytes: a change here is a
    /// new object name, never an edit of this test.
    #[test]
    fn hashes_object_bytes_are_frozen() {
        assert_eq!(HASHES_V1, "hashes-v1");
        let bytes = encode(&def(&["", "lib"]), "abc", &metas("o1")).expect("encode");
        let mut want = vec![1, 0, 0, 0];
        want.extend(b"\x05\0\0\0//p:t\x03\0\0\0abc\x03\0\0\0");
        want.extend(b"\0\0\0\0\0\x02\0\0\0o1");
        want.extend(b"\0\x03\0\0\0lib\x02\0\0\0l1");
        want.extend(b"\x01\0\0\0\0\x02\0\0\0s1");
        assert_eq!(bytes, want);
        let back = decode(&def(&["", "lib"]), "abc", &bytes).expect("decode");
        assert_eq!(*back, *sorted("o1"));
        assert_eq!(in_object_order(&metas("o1")), back, "a run compares equal");
    }

    fn entry(kind: u8, group: &str, hashout: &str) -> Entry {
        Entry {
            kind,
            group: group.to_owned(),
            hashout: hashout.to_owned(),
        }
    }

    /// The object `edit` turns a good one into.
    fn edited(edit: impl FnOnce(&mut Object)) -> Vec<u8> {
        let mut object = Object {
            version: VERSION,
            target: "//p:t".to_owned(),
            hashin: "abc".to_owned(),
            entries: vec![
                entry(OUTPUT, "", "o1"),
                entry(OUTPUT, "lib", "l1"),
                entry(SUPPORT, "", "s1"),
            ],
        };
        edit(&mut object);
        borsh::to_vec(&object).expect("serialize")
    }

    /// I9: each of these is no object at all. The unedited one is read, so
    /// every refusal is its own row's doing.
    #[test]
    fn a_malformed_object_is_refused() {
        let def = def(&["", "lib"]);
        let good = edited(|_| {});
        decode(&def, "abc", &good).expect("the unedited object");

        let mut trailing = good.clone();
        trailing.push(0);
        // Four bytes of version, then a target said to be 4 GiB long.
        let huge_length = [&good[..4], &[0xff; 4], &good[8..]].concat();
        let rows = [
            ("empty", vec![], "deserialize"),
            ("trailing byte", trailing, "deserialize"),
            ("huge length", huge_length, "deserialize"),
            ("version", edited(|o| o.version = 2), "version 2"),
            ("target", edited(|o| o.target = "//p:tt".into()), "//p:tt"),
            ("hashin", edited(|o| o.hashin = "abcd".into()), "abcd"),
            ("kind", edited(|o| o.entries[2].kind = 2), "unknown kind 2"),
            ("no entries", edited(|o| o.entries.clear()), "no entries"),
            (
                "one twice",
                edited(|o| o.entries.insert(0, entry(OUTPUT, "", "o1"))),
                "one twice",
            ),
            (
                "out of order",
                edited(|o| o.entries.swap(0, 1)),
                "out of order",
            ),
            (
                "a group missing",
                edited(|o| drop(o.entries.remove(1))),
                "declares",
            ),
            (
                "a group not declared",
                edited(|o| o.entries.insert(2, entry(OUTPUT, "libs", "x"))),
                "declares",
            ),
            (
                "no hash",
                edited(|o| o.entries[0].hashout.clear()),
                "without a hash",
            ),
            (
                "oversized",
                edited(|o| o.entries[2].hashout = "x".repeat(MAX_BYTES)),
                "bytes",
            ),
        ];
        for (case, bytes, want) in rows {
            let err = decode(&def, "abc", &bytes).expect_err(case);
            assert!(format!("{err:#}").contains(want), "{case}: {err:#}");
        }
        for len in 0..good.len() {
            decode(&def, "abc", &good[..len]).expect_err("truncated");
        }
    }

    /// A result no object can stand for is not published.
    #[test]
    fn a_result_without_one_hash_per_group_is_not_encoded() {
        let twice = || ArtifactMeta::support("s1", "");
        for (case, groups, metas) in [
            ("no output", &[][..], vec![]),
            ("a group skipped", &["", "lib", "doc"][..], metas("o1")),
            (
                "one twice",
                &[""][..],
                vec![ArtifactMeta::output("o", ""), twice(), twice()],
            ),
            ("opaque", &[""][..], vec![ArtifactMeta::opaque("o")]),
        ] {
            encode(&def(groups), "abc", &metas).expect_err(case);
        }
    }

    fn remote(dir: &Path, read: bool, write: bool) -> RemoteCacheDef {
        RemoteCacheDef {
            name: "r".to_owned(),
            uri: format!("file://{}", dir.display()),
            read,
            write,
            concurrency: 4,
            endpoint: None,
            region: None,
            credential: None,
        }
    }

    fn engine(home: &Path, remotes: Vec<RemoteCacheDef>) -> Arc<Engine> {
        let cfg = crate::engine::Config {
            remote_caches: remotes,
            ..crate::engine::Config::for_tests(home)
        };
        Arc::new(Engine::new(cfg).expect("engine"))
    }

    /// Publish what a run made, and wait for its upload.
    async fn publish(engine: &Arc<Engine>, h: &str, replace: bool) {
        let rs = engine.new_state();
        let bg = rs.bg_pending();
        engine
            .publish_hashes(&rs, &def(&["", "lib"]), "abc", &metas(h), replace)
            .await;
        drop(rs);
        let wait = async {
            while bg.load(std::sync::atomic::Ordering::Acquire) > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        };
        let limit = std::time::Duration::from_secs(20);
        tokio::time::timeout(limit, wait).await.expect("uploaded");
    }

    async fn read(engine: &Arc<Engine>) -> Option<Vec<ArtifactMeta>> {
        let (metas, _) = engine
            .published_hashes(&engine.new_state(), &def(&["", "lib"]), "abc")
            .await?;
        Some(metas.to_vec())
    }

    const REMOTE_KEY: &str = "p/t/abc/hashes-v1";

    /// D5: a remote keeps the first object, `--force` replaces it, and the
    /// local copy follows every run.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_object_is_written_once() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let (home, bucket) = (dir.path().join("a"), dir.path().join("r"));
        std::fs::create_dir_all(&bucket).expect("mkdir");
        let one = engine(&home, vec![remote(&bucket, true, true)]);
        // What another machine with an empty local cache reads.
        let other = |name: &str| engine(&dir.path().join(name), vec![remote(&bucket, true, false)]);

        assert_eq!(read(&one).await, None);
        publish(&one, "o1", false).await;
        assert!(bucket.join(REMOTE_KEY).is_file());
        assert_eq!(read(&other("b")).await, Some(sorted("o1")));

        publish(&one, "o2", false).await;
        assert_eq!(read(&one).await, Some(sorted("o2")), "the local copy");
        assert_eq!(read(&other("c")).await, Some(sorted("o1")), "the remote");

        publish(&one, "o3", true).await;
        assert_eq!(read(&one).await, Some(sorted("o3")), "the local copy");
        assert_eq!(read(&other("d")).await, Some(sorted("o3")), "forced");

        // An unusable object is no object: the next run writes a good one.
        std::fs::write(bucket.join(REMOTE_KEY), b"junk").expect("write");
        assert_eq!(read(&other("e")).await, None, "junk is no object");
        publish(&one, "o4", false).await;
        assert_eq!(read(&other("f")).await, Some(sorted("o4")), "healed");
    }

    /// What was read from a remote is kept: the next read needs no remote.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_read_object_is_kept_locally() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let bucket = dir.path().join("r");
        let one = engine(&dir.path().join("a"), vec![remote(&bucket, true, true)]);
        publish(&one, "o1", false).await;
        let two = engine(&dir.path().join("b"), vec![remote(&bucket, true, false)]);
        // A hash-only request asks no remote, whose credential could need a
        // build. It reads the local copy.
        let hash_only = async || {
            let trust = crate::engine::listed::ListedFactsTrust::default();
            let rs = two.new_hash_only_state(parse_addr("//p:t").expect("addr"), trust);
            let def = def(&["", "lib"]);
            let read = two.published_hashes(&rs, &def, "abc").await;
            read.map(|(metas, _)| metas.to_vec())
        };
        assert_eq!(hash_only().await, None);
        assert_eq!(read(&two).await, Some(sorted("o1")));
        assert_eq!(hash_only().await, Some(sorted("o1")));
        std::fs::remove_file(bucket.join(REMOTE_KEY)).expect("remove");
        assert_eq!(read(&two).await, Some(sorted("o1")));
    }

    /// A machine that only reads the remote never writes it, forced or not. A
    /// write-only one still writes only what is absent.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_remote_is_written_as_its_config_allows() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let bucket = dir.path().join("r");
        let reader = engine(&dir.path().join("a"), vec![remote(&bucket, true, false)]);
        publish(&reader, "o1", false).await;
        publish(&reader, "o1", true).await;
        assert!(!bucket.join(REMOTE_KEY).exists());
        assert_eq!(read(&reader).await, Some(sorted("o1")), "the local copy");

        let writer = engine(&dir.path().join("b"), vec![remote(&bucket, false, true)]);
        publish(&writer, "o1", false).await;
        let first = std::fs::read(bucket.join(REMOTE_KEY)).expect("written");
        publish(&writer, "o2", false).await;
        assert_eq!(std::fs::read(bucket.join(REMOTE_KEY)).expect("read"), first);

        // A read-only cache beside a writable one is still left alone.
        let (kept, written) = (dir.path().join("kept"), dir.path().join("written"));
        let read_only = RemoteCacheDef {
            name: "read_only".to_owned(),
            ..remote(&kept, true, false)
        };
        let both = vec![read_only, remote(&written, true, true)];
        let both = engine(&dir.path().join("c"), both);
        publish(&both, "o1", true).await;
        assert!(written.join(REMOTE_KEY).is_file());
        assert!(!kept.join(REMOTE_KEY).exists(), "wrote a read-only cache");
    }

    /// A store that refuses reads and records writes.
    #[derive(Default)]
    struct Unreadable(Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl CacheBackend for Unreadable {
        async fn get_to_file(&self, _: &str, _: &Path) -> anyhow::Result<Option<u64>> {
            anyhow::bail!("refused")
        }
        async fn put_from_file(&self, _: &str, _: &Path) -> anyhow::Result<()> {
            anyhow::bail!("refused")
        }
        async fn read_small(&self, _: &str) -> anyhow::Result<Option<Vec<u8>>> {
            anyhow::bail!("refused")
        }
        async fn write_small(&self, key: &str, _: &[u8]) -> anyhow::Result<()> {
            self.0.lock().expect("lock").push(key.to_owned());
            Ok(())
        }
        async fn exists(&self, _: &str) -> anyhow::Result<bool> {
            anyhow::bail!("refused")
        }
        async fn list_names(&self, _: &str) -> anyhow::Result<Vec<String>> {
            anyhow::bail!("refused")
        }
    }

    /// A store that cannot say whether it has the object is not written, since
    /// that could replace one; `--force` does not ask.
    #[tokio::test]
    async fn an_unknown_presence_is_not_an_absence() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let store = Arc::new(Unreadable::default());
        let backend: Arc<dyn CacheBackend> = store.clone();
        let set = RemoteCacheSet::with_backend(backend, dir.path().to_path_buf());
        let addr = parse_addr("//p:t").expect("addr");
        set.put_hashes(&addr, "abc", b"x", false, |_| true).await;
        assert!(store.0.lock().expect("lock").is_empty());
        set.put_hashes(&addr, "abc", b"x", true, |_| true).await;
        assert_eq!(*store.0.lock().expect("lock"), [REMOTE_KEY]);
    }

    /// Clean, gc and the trim after a run delete a revision through
    /// `gc_entry`: nothing of the target is left, with a manifest or without.
    #[tokio::test(flavor = "multi_thread")]
    async fn deleting_a_revision_deletes_its_hashes() {
        let dir = hcore::fsutil::tempdir().expect("tempdir");
        let engine = engine(dir.path(), vec![]);
        let addr = parse_addr("//p:t").expect("addr");
        for with_manifest in [false, true] {
            if with_manifest {
                let ctoken = StdCancellationToken::new();
                engine
                    .cache_locally(&ctoken, &addr, "abc", vec![], false)
                    .await
                    .expect("cache");
            }
            publish(&engine, "o1", false).await;
            assert_eq!(read(&engine).await, Some(sorted("o1")));
            let engine2 = Arc::clone(&engine);
            let at = addr.clone();
            let left = hcore::blocking::run(move || {
                engine2.gc_entry(&at, "abc")?;
                engine2.local_cache.list_target_entries(&at)
            })
            .await
            .expect("gc");
            assert!(left.is_empty(), "manifest: {with_manifest}: {left:?}");
            assert_eq!(read(&engine).await, None);
        }
    }
}
