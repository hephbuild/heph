#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! End-to-end coverage for the `test_race` targets.
//!
//! `plugin-go`'s unit tests cover the rest of race mode in milliseconds: the
//! flags that reach `go tool compile`, the addresses and cache keys, and the
//! archives of the link. Only a real build can prove that the binary is
//! *instrumented* and reports a real data race.
//!
//! [`race_detects_a_real_data_race`] is the most important test. A `test_race`
//! that silently dropped `-race` would still build, run and pass, and so report
//! a clean run for racy code. That test fails unless TSan is active.
//! [`race_passes_on_a_clean_package`] covers the opposite: a detector that
//! reports a race in every program is broken too.
//!
//! These tests build the standard library with `-race` (a separate archive set
//! from the ordinary one), so they are slower than the rest of the suite.

mod common;

use common::{fixture, make_workspace, require_go};

/// A race build of a correctly synchronised package runs and exits clean. This
/// covers `go install -race std`, the instrumented compile of each package, the
/// `runtime/race` archive added to the link, and the non-PIE buildmode on linux.
#[tokio::test]
async fn race_passes_on_a_clean_package() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("race")?;
    let ws = make_workspace(dir)?;
    ws.run("//clean:test_race@v=host").await?;
    Ok(())
}

/// A package with an unguarded concurrent write fails under `test_race`, with
/// the detector's own report in the output.
///
/// The fixture's assertion is loose on purpose (`want >= 1`), so only the race
/// detector can make the test fail.
#[tokio::test]
async fn race_detects_a_real_data_race() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("race")?;
    let ws = make_workspace(dir)?;
    // Empty when the target *succeeded*, which the assertion below reports as a
    // failure.
    let err = ws
        .run("//racy:test_race@v=host")
        .await
        .err()
        .map(|e| format!("{e:#}"))
        .unwrap_or_default();
    assert!(
        RACE_MARKERS.iter().any(|m| err.contains(m)),
        "test_race must fail with the race detector's report on a package with a \
         real data race (empty means it wrongly passed); got: {err}"
    );
    Ok(())
}

/// A race build of a main package (`build@race=1`) links with `-race`: the
/// binary it produces reports a real data race and exits non-zero. Every archive
/// under it is race-instrumented, so a link without `-race` fails on undefined
/// `__tsan_*` symbols.
///
/// A race binary of a program with no imports links and runs too: `runtime/race`
/// does not import `runtime`, which the linker needs.
///
/// macOS only: `target_bin::check_race_binary` refuses a race binary for any
/// other OS, where the link would need cgo and a C toolchain. So CI runs it in the
/// `Test darwin/arm64` job, by its name in the `ci-go-smoke` nextest profile.
#[cfg(target_os = "macos")]
#[tokio::test]
async fn a_race_binary_links_and_detects_a_race() -> anyhow::Result<()> {
    use anyhow::Context as _;
    use std::os::unix::fs::PermissionsExt as _;
    require_go!();
    let dir = fixture("race")?;
    let ws = make_workspace(dir)?;
    let tmp = tempfile::tempdir()?;
    let mut outputs = Vec::new();
    for pkg in ["none", "racymain"] {
        let addr = format!("//{pkg}:build@race=1,v=host");
        let bytes = common::artifact_bytes(&*ws.run(&addr).await?);
        let bin = tmp.path().join(pkg);
        std::fs::write(&bin, bytes)?;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))?;
        let out = std::process::Command::new(&bin)
            .output()
            .with_context(|| format!("running the binary {addr} built"))?;
        outputs.push(out);
    }
    let [none, out] = &outputs[..] else {
        anyhow::bail!("two binaries ran");
    };
    assert!(
        none.status.success(),
        "a race binary without a race must exit zero: {none:?}"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "a race binary must exit non-zero on a data race: {out:?}"
    );
    assert!(
        stderr.contains("WARNING: DATA RACE"),
        "a race binary must report the race; stderr: {stderr}"
    );
    Ok(())
}

/// Strings that only a ThreadSanitizer report produces, any one of which proves
/// the binary was instrumented and fired.
///
/// One line is not enough. The error holds only the **last lines** of the
/// process log (`Engine::DEFAULT_LOG_TAIL_LINES`), and deep goroutine stacks in
/// the final report can push `race detected during execution of test` out of
/// them. The test would then fail although the detector works.
///
/// `==================` delimits every report, so it is always within the last
/// few lines of a binary that fails on a race.
const RACE_MARKERS: &[&str] = &[
    // The report's own delimiter, always at or near the end of the output.
    "==================",
    // The banner, when the report is short enough to fit.
    "DATA RACE",
    // `testing`'s summary, when the race is caught during the test rather than
    // at exit.
    "race detected during execution of test",
];

/// The control for [`race_detects_a_real_data_race`]: the *same* racy package
/// passes under the ordinary `test` target. So the failure there comes from the
/// instrumentation and not from a broken fixture, and race mode does not change
/// the ordinary target.
#[tokio::test]
async fn ordinary_test_ignores_the_race() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("race")?;
    let ws = make_workspace(dir)?;
    ws.run("//racy:test@v=host").await?;
    Ok(())
}
