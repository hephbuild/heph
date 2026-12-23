//! `cache.remote = "hashin"` over the real engine and BUILD files (spec
//! "published output hashes", H1 to H7): a target whose files stay off the
//! remote cache and whose dependents are keyed on its `hashin`, so a machine
//! that has their results never runs it.
//!
//! `//pkg:hp` runs under the counting `hostpaths` driver of [`host_paths`],
//! standing in for nix: it declares a host path, and each run writes a new
//! value, so a key that read its real output would differ on every machine.
//!
//! [`host_paths`]: super::host_paths

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::drain;
use crate::host_paths::{Knobs, engine, write_pkg};
use heph::engine::{Engine, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use std::path::Path;
use std::sync::Arc;

/// `mid` reads `hp`; `top` reads `mid`.
const BUILD: &str = r#"
target(name = "hp", driver = "hostpaths", run = "echo $RANDOM$RANDOM$RANDOM > $OUT",
       out = "o.txt", cache = {"remote": "hashin"})
target(name = "mid", driver = "bash", deps = {"in": ["//pkg:hp"]},
       run = "cat $SRC_IN > /dev/null; echo mid > $OUT", out = "m.txt")
target(name = "top", driver = "bash", deps = {"in": ["//pkg:mid"]},
       run = "cat $SRC_IN > $OUT", out = "t.txt")
"#;

/// The `hashin` of `addr` on a request of its own, and what must run before
/// it is used.
async fn key(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<(String, Vec<String>)> {
    let rs = engine.new_state();
    let meta = Arc::clone(engine)
        .meta(rs.clone(), &parse_addr(addr)?)
        .await?;
    drain(rs).await;
    Ok((
        meta.hashin,
        meta.realize.iter().map(|a| a.format()).collect(),
    ))
}

/// Resolve `addr` as a dependent's key does: no files.
async fn resolve(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<()> {
    let rs = engine.new_state();
    Arc::clone(engine)
        .result_addr(
            rs.clone(),
            &parse_addr(addr)?,
            OutputMatcher::None,
            &ResultOptions::default(),
        )
        .await?;
    drain(rs).await;
    Ok(())
}

fn knobs(root: &Path) -> Arc<Knobs> {
    Knobs::new(vec![root.join("store-path")])
}

/// H1, H2: computing a dependent's key runs nothing, and the key is the same
/// once the target has run. Its `realize` set names the target.
#[tokio::test(flavor = "multi_thread")]
async fn hashin_mode_keys_are_stable() -> anyhow::Result<()> {
    let root = hcore::fsutil::tempdir()?;
    write_pkg(root.path(), BUILD);
    let knobs = knobs(root.path());
    let engine = engine(root.path(), &knobs, None)?;

    let before = key(&engine, "//pkg:mid").await?;
    assert_eq!(knobs.runs("hp"), 0, "keying a dependent ran it");
    assert_eq!(before.1, ["//pkg:hp"]);

    resolve(&engine, "//pkg:hp").await?;
    assert_eq!(knobs.runs("hp"), 1);
    assert_eq!(key(&engine, "//pkg:mid").await?, before);
    Ok(())
}

/// H3: on a cold machine whose remote holds the dependents, neither resolving
/// them nor keying what is above them runs the target, direct or not.
#[tokio::test(flavor = "multi_thread")]
async fn a_cold_hit_does_not_run_a_hashin_target() -> anyhow::Result<()> {
    let remote = hcore::fsutil::tempdir()?;
    let warm = hcore::fsutil::tempdir()?;
    write_pkg(warm.path(), BUILD);
    let warm_knobs = knobs(warm.path());
    let warm_engine = engine(warm.path(), &warm_knobs, Some(remote.path()))?;
    resolve(&warm_engine, "//pkg:top").await?;
    assert_eq!(warm_knobs.runs("hp"), 1);

    let cold = hcore::fsutil::tempdir()?;
    write_pkg(cold.path(), BUILD);
    let cold_knobs = knobs(cold.path());
    let cold_engine = engine(cold.path(), &cold_knobs, Some(remote.path()))?;
    resolve(&cold_engine, "//pkg:mid").await?;
    resolve(&cold_engine, "//pkg:top").await?;
    assert_eq!(cold_knobs.runs("hp"), 0, "a remote hit ran it");

    // Known through the cached `mid`, though only `mid` was keyed over it.
    let (hashin, realize) = key(&cold_engine, "//pkg:top").await?;
    assert_eq!(realize, ["//pkg:hp"]);
    assert_eq!(hashin, key(&warm_engine, "//pkg:top").await?.0);
    Ok(())
}
