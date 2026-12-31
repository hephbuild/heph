//! The standard library, compiled and analyzed once for every lint test.
//!
//! A lint reads std's archives ([`STD_INSTALL`]) and std's facts
//! ([`STD_FACTS`]). Each test has a workspace with an empty cache. Without this
//! module each test would build both, which takes over ten times as long as the
//! lint under test. Here the first test process that needs them builds them into
//! a `file://` remote cache, and every other workspace reads that cache.
//!
//! A stale entry cannot be used by mistake: heph looks up its own cache keys,
//! and a workspace whose std differs misses and builds.

use super::{Tools, workspace_builder};
use anyhow::Context as _;
use hcore::events::CacheOutcomeKind;
use heph::engine::RemoteCacheDef;
use htestkit::Workspace;
use std::hash::{Hash as _, Hasher as _};
use std::io::BufRead as _;
use std::path::{Path, PathBuf};

/// The compiled standard library of the `host` variant.
pub const STD_INSTALL: &str = "//@heph/go/std:install@v=host,vp=\"\"";
/// The facts of the whole standard library, in the `host` variant.
pub const STD_FACTS: &str = "//@heph/go/std:_lint-facts@v=host,vp=\"\"";

/// Names this test binary's caches. Per binary, because seeding removes the
/// caches of other fingerprints, and another binary may be using its own.
const PREFIX: &str = concat!("shared-std.", env!("CARGO_CRATE_NAME"), ".");

/// The shared cache, read-only, seeded if no process has done it yet. What a
/// test builds itself never reaches another test.
pub(super) fn read_only() -> anyhow::Result<RemoteCacheDef> {
    static CACHE: std::sync::OnceLock<Result<PathBuf, String>> = std::sync::OnceLock::new();
    let dir = CACHE
        .get_or_init(|| seeded().map_err(|e| format!("{e:#}")))
        .as_deref()
        .map_err(|e| anyhow::anyhow!("seed the shared std cache: {e}"))?;
    Ok(cache_def(dir, false))
}

pub fn cache_def(dir: &Path, write: bool) -> RemoteCacheDef {
    RemoteCacheDef {
        name: "shared_std".to_string(),
        uri: format!("file://{}", dir.display()),
        read: !write,
        write,
        concurrency: 10,
        endpoint: None,
        region: None,
        credential: None,
    }
}

/// The seeded cache's directory. nextest runs one process per test, so a file
/// lock makes one of them seed while the others wait. The marker is written
/// last: a seed that died part-way has none, and is redone.
fn seeded() -> anyhow::Result<PathBuf> {
    let tmp = super::target_tmpdir()?;
    // Released when it drops, at the end of this function.
    let _lock = super::lock_file(&tmp.join(format!("{PREFIX}lock")))?;
    let name = format!("{PREFIX}{}", fingerprint()?);
    let dir = tmp.join(&name);
    let cache = dir.join("cache");
    let marker = dir.join("complete");
    if marker.is_file() {
        return Ok(cache);
    }
    remove_caches(&tmp)?;
    std::fs::create_dir_all(&cache).with_context(|| format!("create {}", cache.display()))?;
    // The harness is sync and called on a test's runtime, which cannot block
    // on another: the seed gets a thread and a runtime of its own.
    let into = cache.clone();
    std::thread::spawn(move || seed(&into))
        .join()
        .map_err(|_panic| anyhow::anyhow!("the seeding thread panicked"))??;
    std::fs::write(&marker, "").with_context(|| format!("write {}", marker.display()))?;
    Ok(cache)
}

/// Removes this binary's caches, whatever their fingerprint: a rebuilt test
/// binary or heph-govet leaves the previous one unused, and each holds a
/// compiled std.
fn remove_caches(tmp: &Path) -> anyhow::Result<()> {
    for entry in std::fs::read_dir(tmp).with_context(|| format!("read {}", tmp.display()))? {
        let entry = entry.with_context(|| format!("read an entry of {}", tmp.display()))?;
        let ours = entry.file_name().to_string_lossy().starts_with(PREFIX);
        let path = entry.path();
        if ours && path.is_dir() {
            hcore::fsutil::remove_dir_all(&path)
                .with_context(|| format!("remove {}", path.display()))?;
        }
    }
    Ok(())
}

/// What decides the two targets' cache keys, so a cache whose entries no test
/// would hit is seeded again: this test binary (heph is linked into it), the
/// host `go`, and heph-govet. heph-govet counts by content, since each process
/// rewrites the file ([`super::build_tree_govet`]).
fn fingerprint() -> anyhow::Result<String> {
    let mut h = std::hash::DefaultHasher::new();
    let exe = std::env::current_exe().context("locate the test binary")?;
    let meta = std::fs::metadata(&exe).with_context(|| format!("stat {}", exe.display()))?;
    let mtime = meta
        .modified()
        .with_context(|| format!("read the mtime of {}", exe.display()))?;
    (&exe, meta.len(), mtime).hash(&mut h);
    super::go_bin_path().hash(&mut h);
    let govet = super::tree_govet_bin()?;
    govet.hash(&mut h);
    let mut file = std::io::BufReader::with_capacity(
        1 << 20,
        std::fs::File::open(govet).with_context(|| format!("open {govet}"))?,
    );
    loop {
        let chunk = file.fill_buf().with_context(|| format!("read {govet}"))?;
        if chunk.is_empty() {
            break;
        }
        h.write(chunk);
        let read = chunk.len();
        file.consume(read);
    }
    Ok(format!("{:016x}", h.finish()))
}

/// Builds the two targets into the cache at `dir`, then checks that a second
/// workspace gets them from it: a failed upload is only a warning to the
/// engine, and would leave every test building std again.
fn seed(dir: &Path) -> anyhow::Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build the seeding runtime")?;
    runtime.block_on(async {
        let ws = seed_workspace(cache_def(dir, true))?;
        for addr in [STD_INSTALL, STD_FACTS] {
            // Waits for the uploads. `run_drained` gives up after 30s, and what
            // it waits for includes removing std's sandbox, slow on a loaded
            // machine.
            if let Err(err) = super::cache_outcomes(&ws, addr).await {
                // `err` only marks the failure; a second run's names the cause.
                let cause = ws.run(addr).await.err().unwrap_or(err);
                return Err(cause.context(format!("build {addr}")));
            }
        }
        let reader = seed_workspace(cache_def(dir, false))?;
        for addr in [STD_INSTALL, STD_FACTS] {
            let want = heph::htaddr::parse_addr(addr)?.format();
            let outcomes = super::cache_outcomes(&reader, addr).await?;
            anyhow::ensure!(
                outcomes.contains(&(want, CacheOutcomeKind::RemoteHit)),
                "{addr} was built but not uploaded: {outcomes:#?}"
            );
        }
        Ok(())
    })
}

/// A module with no package: the two targets are std's own.
fn seed_workspace(cache: RemoteCacheDef) -> anyhow::Result<Workspace> {
    let dir = hcore::fsutil::tempdir().context("create the seeding workspace")?;
    std::fs::write(
        dir.path().join("go.mod"),
        "module example.com/seed\n\ngo 1.21\n",
    )
    .context("write the seeding workspace's go.mod")?;
    workspace_builder(
        dir,
        false,
        true,
        &[],
        super::HOST_GO,
        None,
        Tools::TREE_GOVET,
    )?
    .with_remote_caches(vec![cache])
    .build()
    .context("build the seeding workspace")
}
