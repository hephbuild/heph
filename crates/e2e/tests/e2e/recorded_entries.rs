//! Cache entries that a released heph wrote, read by this one.
//!
//! `recorded_entries/` holds a small workspace and the two caches that
//! `v1.0.0-alpha-build.675.4635+g0a5ff686` (key format `k3`) left after
//! building it. Its README says how, and why no newer heph may write them
//! again. A heph that writes `k3` keys hits these entries, which proves that the
//! recording is right. This heph writes `k4` keys, so every target misses them
//! on the same files.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{artifact_string, run_drain_events};
use anyhow::Context as _;
use hcore::events::CacheOutcomeKind::{self, LocalHit, Miss};
use hcore::fsutil::copy_tree;
use heph::engine::Discovery;
use heph::engine::event::BuildEventKind;
use heph::htmatcher::Matcher;
use heph::htpkg::PkgBuf;
use heph::pluginexec;
use htestkit::{Workspace, WorkspaceBuilder};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const TARGETS: [&str; 4] = [
    "//recorded:copy",
    "//recorded:pair",
    "//recorded:text",
    "//recorded:top",
];

/// What the release built. All but the copy are random, so a target that ran
/// again would not have this content.
const BUILT: [(&str, &str); 4] = [
    ("//recorded:copy", "the input\n"),
    (
        "//recorded:pair",
        "left 153292565711623\nright 11010311542198\n",
    ),
    ("//recorded:text", "text 6243121659108\n"),
    (
        "//recorded:top",
        "text 6243121659108\nthe input\ntop 8968162139863\n",
    ),
];

#[derive(Clone, Copy)]
enum Store {
    Local,
    Remote,
}

fn recorded(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/e2e/recorded_entries")
        .join(name)
}

fn copy_file(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::copy(from, to).map(drop)
}

/// The recorded workspace with one of the recorded caches and an empty other
/// one, all copies in a directory of its own.
fn workspace(store: Store) -> anyhow::Result<Workspace> {
    let dir = hcore::fsutil::tempdir().context("creating the workspace")?;
    let root = dir.path().to_path_buf();
    copy_tree(&recorded("workspace"), &root, copy_file)?;

    // As in the README's `.hephconfig`.
    let mut opts = hplugin::config::Options::new();
    opts.insert("coreutils".to_owned(), false.into());
    opts.insert("path".to_owned(), vec!["/usr/bin", "/bin"].into());
    let mut builder = WorkspaceBuilder::from_dir(dir)
        .with_provider(|init| crate::common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(pluginexec::Driver::from_options_exec(&opts)?))
        .with_managed_driver(Box::new(pluginexec::Driver::from_options_bash(&opts)?));
    match store {
        Store::Local => copy_tree(&recorded("local"), &root.join(".heph/cache"), copy_file)?,
        Store::Remote => {
            let remote = root.join(".remote");
            copy_tree(&recorded("remote"), &remote, copy_file)?;
            builder = builder.with_remote_cache(format!("file://{}", remote.display()));
        }
    }
    builder.build()
}

/// What building every target of the workspace did.
struct Built {
    /// How the caches answered for each target.
    outcomes: Vec<(String, CacheOutcomeKind)>,
    /// The targets that ran, without the target of the source file, which is
    /// read and never cached.
    ran: BTreeSet<String>,
    /// The content of each target's outputs, in the groups' order.
    contents: BTreeMap<String, String>,
}

async fn build(ws: &Workspace) -> anyhow::Result<Built> {
    let all = Matcher::Package(PkgBuf::from("recorded"));
    let (batch, events) = run_drain_events(&ws.engine, &all).await;
    let batch = batch?;
    anyhow::ensure!(batch.errors.is_empty(), "{:?}", batch.errors);
    let (mut outcomes, mut ran) = (Vec::new(), BTreeSet::new());
    for event in events {
        match event.kind {
            BuildEventKind::CacheOutcome { addr, outcome, .. } => outcomes.push((addr, outcome)),
            BuildEventKind::ExecuteStart { addr, .. } if !addr.starts_with("//@heph/fs:file@") => {
                ran.insert(addr);
            }
            _ => {}
        }
    }
    outcomes.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Built {
        outcomes,
        ran,
        contents: batch
            .ok
            .iter()
            .map(|(addr, result)| (addr.format(), artifact_string(result)))
            .collect(),
    })
}

fn owned<T>(rows: impl IntoIterator<Item = (&'static str, T)>) -> Vec<(String, T)> {
    rows.into_iter().map(|(a, t)| (a.to_owned(), t)).collect()
}

/// Every target of `built` was answered with `outcome`.
fn assert_all(built: &Built, outcome: CacheOutcomeKind) {
    assert_eq!(built.outcomes, owned(TARGETS.map(|addr| (addr, outcome))));
}

/// Every target of `ws` misses the release's entries and runs. No content of
/// the release's entries is in what the targets make.
async fn all_miss(ws: &Workspace) -> anyhow::Result<()> {
    let built = build(ws).await?;
    assert_all(&built, Miss);
    assert_eq!(built.ran, TARGETS.map(str::to_owned).into());
    for (addr, released) in BUILT {
        let now = built.contents.get(addr).map(String::as_str);
        match addr {
            // The one target that isn't random.
            "//recorded:copy" => assert_eq!(now, Some(released)),
            _ => assert_ne!(now, Some(released), "{addr}"),
        }
    }
    Ok(())
}

/// The text of a key names its format, so an entry under a key of another
/// format is never found, whatever its hash. The remote cache here is a
/// directory that the released heph could still use.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_scheme_never_hits() -> anyhow::Result<()> {
    all_miss(&workspace(Store::Local)?).await?;
    let ws = workspace(Store::Remote)?;
    all_miss(&ws).await?;
    let released = recorded("remote");
    for file in files(&released)? {
        let still = ws.dir.path().join(".remote");
        let still = still.join(file.strip_prefix(&released)?);
        assert_eq!(std::fs::read(&still)?, std::fs::read(&file)?, "{still:?}");
    }
    Ok(())
}

/// In the local store, the release's entries are treated as any older
/// revisions. `clean` removes them, and a sweep keeps none beside a new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn old_entries_are_trimmed() -> anyhow::Result<()> {
    let ws = workspace(Store::Local)?;
    let all = Matcher::Package(PkgBuf::from("recorded"));
    let rs = ws.engine.new_state();
    let engine = Arc::clone(&ws.engine);
    let cleaned = engine.clean(rs, &all, Discovery::Complete).await?;
    assert_eq!(cleaned.targets_cleaned, TARGETS.len(), "{cleaned:?}");
    assert_eq!(cleaned.revisions_removed, TARGETS.len(), "{cleaned:?}");
    assert_eq!(cleaned.errored, 0, "{cleaned:?}");

    let ws = workspace(Store::Local)?;
    let swept = Arc::clone(&ws.engine).gc_all(ws.engine.new_state()).await?;
    assert_eq!(
        swept.revisions_kept,
        TARGETS.len(),
        "the only ones there are"
    );
    all_miss(&ws).await?;
    let swept = Arc::clone(&ws.engine).gc_all(ws.engine.new_state()).await?;
    assert_eq!(swept.errored, 0, "{swept:?}");
    // One of each target is left, and it is the new one.
    assert_eq!(swept.revisions_kept, TARGETS.len(), "{swept:?}");
    assert_all(&build(&ws).await?, LocalHit);
    Ok(())
}

/// Every file under `dir`.
fn files(dir: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).with_context(|| format!("listing {dir:?}"))? {
        let path = entry?.path();
        match path.is_dir() {
            true => found.extend(files(&path)?),
            false => found.push(path),
        }
    }
    Ok(found)
}
