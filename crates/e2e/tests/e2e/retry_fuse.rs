#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! engine-retry D8 under FUSE: a retried attempt sees nothing an earlier
//! attempt wrote through the mount.
//!
//! - `fuse_attempt_leaves_nothing`: with the engine mapping sandboxes through
//!   fake FUSE roots (`set_fake_fuse_dirs`, no mount), a file in the upper
//!   layer from before the first attempt, and one written there during
//!   attempt 1, are gone when attempt 2 starts: the pre-run removal
//!   (`PerAddr::prepare`) and the retry's reclaim both take the upper layer.
//! - `fuse_kernel_cache_shows_no_deleted_file`: on a real mount, attempt 2
//!   `stat`s, through the mount, a file attempt 1 created there, and finds it
//!   absent: the engine waits out the mount's entry TTL after the reclaim,
//!   or the kernel would still show it. Runs only where a FUSE sandbox can be
//!   mounted, and skips with the reason elsewhere: CI's macOS runners have no
//!   macFUSE, and its Linux runners refuse the mount (`allow_other` needs
//!   `user_allow_other` in /etc/fuse.conf).

use crate::decl_site_hashin::write;
use crate::retry_hash::fault_engine;
use anyhow::Context as _;
use heph::engine::config_yaml::FuseEnabled;
use heph::engine::fault_driver::{DriverFaults, Fault};
use heph::engine::{Config, Engine, FuseConfig, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use hplugin::error::RetryableKind;
use std::sync::Arc;
use std::time::Duration;

/// The bound on anything that could hang.
const BOUND: Duration = Duration::from_secs(60);

/// `//p:t` on the fault driver, retried back to back.
const BUILD: &str = r#"
target(
    name = "t",
    driver = "fault",
    run = "echo ok > $OUT",
    out = "out.txt",
    retry = {"max_retries": 3, "backoff": {"initial": 0, "max": 0}},
)
"#;

fn transport() -> Fault {
    Fault::Retryable(RetryableKind::Transport)
}

/// Run `//p:t` on its own task, bounded.
fn spawn_run(engine: &Arc<Engine>) -> tokio::task::JoinHandle<anyhow::Result<String>> {
    let engine = Arc::clone(engine);
    tokio::spawn(async move {
        let res = tokio::time::timeout(
            BOUND,
            Arc::clone(&engine).result_addr(
                engine.new_state(),
                &parse_addr("//p:t")?,
                OutputMatcher::All,
                &ResultOptions::default(),
            ),
        )
        .await
        .with_context(|| format!("//p:t did not finish within {BOUND:?}"))??;
        Ok(crate::common::artifact_string(&res).trim().to_string())
    })
}

async fn started(faults: &DriverFaults, n: usize) {
    tokio::time::timeout(BOUND, faults.started(n))
        .await
        .unwrap_or_else(|_| panic!("run {n} never started"));
}

#[tokio::test]
async fn fuse_attempt_leaves_nothing() -> anyhow::Result<()> {
    let dir = hcore::fsutil::tempdir()?;
    write(dir.path(), "p/BUILD", BUILD);
    let fake = hcore::fsutil::tempdir()?;
    let (lower, upper) = (fake.path().join("lower"), fake.path().join("upper"));
    let faults = Arc::new(
        DriverFaults::new()
            .plan([transport()])
            .gate([1, 2])
            .leave_file("left-by-an-attempt"),
    );
    let engine = fault_engine(Config::for_tests(dir.path()), &faults, |e| {
        e.set_fake_fuse_dirs(lower, upper.clone())
    })?;
    // `//p:t`'s upper layer: where its writes through the mount would be.
    let upper_t = upper.join("p").join("__target_t");
    let predecessor = upper_t.join("ws/left-by-a-predecessor");
    let attempt_1 = upper_t.join("ws/left-by-attempt-1");
    std::fs::create_dir_all(upper_t.join("ws"))?;
    std::fs::write(&predecessor, b"x")?;

    let run = spawn_run(&engine);
    started(&faults, 1).await;
    assert!(
        !predecessor.exists(),
        "the first attempt's pre-run removal leaves a predecessor's upper layer"
    );
    // Attempt 1 writes through the mount, into the upper layer.
    std::fs::create_dir_all(upper_t.join("ws"))?;
    std::fs::write(&attempt_1, b"x")?;
    faults.open(1);

    started(&faults, 2).await;
    assert!(
        !attempt_1.exists(),
        "attempt 2 starts with attempt 1's upper-layer file still there"
    );
    faults.open(1);

    assert_eq!(run.await??, "ok");
    assert_eq!(faults.runs(), 2);
    assert_eq!(
        faults.leftovers(),
        [false, false],
        "and the plain directory is as clean"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fuse_kernel_cache_shows_no_deleted_file() -> anyhow::Result<()> {
    if let heph::sandboxfuse::FuseSupport::Unavailable(reason) = heph::sandboxfuse::support_check()
    {
        eprintln!("skipping fuse_kernel_cache_shows_no_deleted_file: {reason}");
        return Ok(());
    }
    let dir = hcore::fsutil::tempdir()?;
    write(dir.path(), "p/BUILD", BUILD);
    let faults = Arc::new(
        DriverFaults::new()
            .plan([transport()])
            .leave_file("left-by-an-attempt"),
    );
    let config = Config {
        fuse: FuseConfig {
            enabled: Some(FuseEnabled::On),
        },
        ..Config::for_tests(dir.path())
    };
    // Forced on, the engine comes up mounted or not at all.
    let engine = match fault_engine(config, &faults, |_| {}) {
        Ok(engine) => engine,
        Err(e) => {
            eprintln!("skipping fuse_kernel_cache_shows_no_deleted_file: the mount failed: {e:#}");
            return Ok(());
        }
    };

    assert_eq!(spawn_run(&engine).await??, "ok");
    assert_eq!(faults.runs(), 2);
    // Attempt 1 created the file through the mount, and found none; attempt
    // 2 looked for it through the mount after the reclaim removed it.
    assert_eq!(
        faults.leftovers(),
        [false, false],
        "attempt 2 saw attempt 1's file through the mount"
    );
    Ok(())
}
