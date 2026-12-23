//! `cache.remote = "hashout"` over the real engine and BUILD files (spec
//! "published output hashes"): a target whose files stay off the remote cache
//! and whose output hashes go there instead. The object itself is tested in
//! the engine's `published_hashes`.
//!
//! `//pkg:hp` runs under the counting `hostpaths` driver of [`host_paths`],
//! standing in for nix.
//!
//! [`host_paths`]: super::host_paths

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::drain;
use crate::host_paths::{Knobs, engine, write_pkg};
use anyhow::Context as _;
use heph::engine::{Engine, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

/// `hp` writes a new value each run; `mid` reads it, and `fixed`'s is constant.
const BUILD: &str = r#"
target(name = "hp", driver = "hostpaths", run = "echo $RANDOM$RANDOM$RANDOM > $OUT",
       out = "o.txt", cache = {"remote": @REMOTE@})
target(name = "mid", driver = "hostpaths", deps = {"in": ["//pkg:hp"]},
       run = "cat $SRC_IN > /dev/null; echo mid > $OUT", out = "m.txt", cache = {"remote": False})
target(name = "fixed", driver = "hostpaths", run = "echo fixed > $OUT",
       out = "f.txt", cache = {"remote": @REMOTE@})
target(name = "over_fixed", driver = "hostpaths", deps = {"in": ["//pkg:fixed"]},
       run = "cat $SRC_IN > $OUT", out = "of.txt", cache = {"remote": False})
"#;

/// A machine of its own, sharing `remote`.
struct Machine {
    engine: Arc<Engine>,
    knobs: Arc<Knobs>,
    _root: hcore::fsutil::TempDir,
}

impl Machine {
    fn new(mode: &str, remote: &Path) -> anyhow::Result<Self> {
        let root = hcore::fsutil::tempdir()?;
        write_pkg(root.path(), &BUILD.replace("@REMOTE@", mode));
        let knobs = Knobs::new(vec![root.path().join("store-path")]);
        Ok(Self {
            engine: engine(root.path(), &knobs, Some(remote))?,
            knobs,
            _root: root,
        })
    }

    async fn run(&self, addr: &str, force: bool) -> anyhow::Result<()> {
        let rs = self.engine.new_state();
        let opts = ResultOptions {
            force,
            ..Default::default()
        };
        Arc::clone(&self.engine)
            .result_addr(rs.clone(), &parse_addr(addr)?, OutputMatcher::All, &opts)
            .await?;
        drain(rs).await;
        Ok(())
    }

    async fn hashin(&self, addr: &str) -> anyhow::Result<String> {
        let rs = self.engine.new_state();
        let meta = Arc::clone(&self.engine)
            .meta(rs.clone(), &parse_addr(addr)?)
            .await?;
        drain(rs).await;
        Ok(meta.hashin)
    }
}

/// Every object on the remote, by name relative to it.
fn objects(remote: &Path) -> anyhow::Result<BTreeMap<String, Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![remote.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("list {}", dir.display()))? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let name = path.strip_prefix(remote)?.display().to_string();
            found.insert(name, std::fs::read(&path)?);
        }
    }
    Ok(found)
}

/// Only the hashes reach the remote, from a run that has declared a host path
/// too, and a local hit sends nothing (E6). `False` sends nothing at all.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_run_publishes_and_only_hashes() -> anyhow::Result<()> {
    let remote = hcore::fsutil::tempdir()?;
    let off = Machine::new("False", remote.path())?;
    off.run("//pkg:hp", false).await?;
    assert_eq!(objects(remote.path())?, BTreeMap::new());

    let machine = Machine::new("\"hashout\"", remote.path())?;
    machine.run("//pkg:hp", false).await?;
    let name = format!("pkg/hp/{}/hashes-v1", machine.hashin("//pkg:hp").await?);
    let sent = objects(remote.path())?;
    assert_eq!(sent.keys().collect::<Vec<_>>(), [&name]);

    std::fs::remove_file(remote.path().join(&name))?;
    machine.run("//pkg:hp", false).await?;
    assert_eq!(machine.knobs.runs("hp"), 1, "want a local hit");
    assert_eq!(objects(remote.path())?, BTreeMap::new(), "a hit published");
    Ok(())
}

/// D5: a second machine whose output differs leaves the object as it is, until
/// its run is forced.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_run_replaces_the_published_hashes() -> anyhow::Result<()> {
    let remote = hcore::fsutil::tempdir()?;
    let one = Machine::new("\"hashout\"", remote.path())?;
    one.run("//pkg:hp", false).await?;
    let first = objects(remote.path())?;
    assert_eq!(first.len(), 1);

    let two = Machine::new("\"hashout\"", remote.path())?;
    two.run("//pkg:hp", false).await?;
    assert_eq!(two.knobs.runs("hp"), 1);
    assert_eq!(objects(remote.path())?, first, "a plain run replaced it");

    two.run("//pkg:hp", true).await?;
    let forced = objects(remote.path())?;
    assert!(forced.keys().eq(first.keys()), "{forced:?}");
    assert_ne!(forced, first, "a forced run did not replace it");
    Ok(())
}

/// A store that cannot be written costs the build nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_upload_does_not_fail_the_run() -> anyhow::Result<()> {
    let dir = hcore::fsutil::tempdir()?;
    // The bucket's `pkg` is a file, so no object can go under it.
    std::fs::write(dir.path().join("pkg"), b"")?;
    let machine = Machine::new("\"hashout\"", dir.path())?;
    machine.run("//pkg:mid", false).await?;
    assert_eq!(objects(dir.path())?.len(), 1, "the file alone");
    Ok(())
}

/// Dependents are keyed on the same real hashes as with `False`.
#[tokio::test(flavor = "multi_thread")]
async fn hashout_keys_a_dependent_as_false_does() -> anyhow::Result<()> {
    let remote = hcore::fsutil::tempdir()?;
    let mut keys = Vec::new();
    for mode in ["False", "\"hashout\"", "\"hashin\""] {
        let machine = Machine::new(mode, remote.path())?;
        keys.push(machine.hashin("//pkg:over_fixed").await?);
    }
    let [off, hashout, hashin] = keys.as_slice() else {
        anyhow::bail!("three modes")
    };
    assert_eq!(hashout, off);
    assert_ne!(hashin, off, "\"hashin\" is keyed otherwise");
    Ok(())
}
