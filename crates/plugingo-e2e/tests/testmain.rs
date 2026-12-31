#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! End-to-end coverage for the generated `testmain.go` running against the
//! **pinned** Go SDK.
//!
//! The generated runner has two shapes (see `plugingo::gen_testmain`). Without a
//! `TestMain` it ends in `hephExit(m.Run(), …)`, which is public API and safe
//! across releases. *With* one it calls `TestMain(m)` and then reads the status
//! by reflection:
//!
//! ```go
//! hephExit(int(reflect.ValueOf(m).Elem().FieldByName("exitCode").Int()), …)
//! ```
//!
//! `exitCode` is an **unexported field of `testing.M`**, so a Go release can
//! change it. `FieldByName` on a name that does not exist returns the zero
//! `Value`, whose `Int()` panics. If the name came to mean something else, the
//! runner would report the wrong status. Either failure arrives with a Go
//! upgrade, not with a heph change.
//!
//! The other tests that run a `TestMain` use the host `go` (whatever `pkgs.go`
//! is), which can be older than the version the provider pins. Only this test
//! reads the field from the pinned SDK's `testing.M`.
//!
//! One test asserts both a pass and a failure. A reflection read that silently
//! yielded 0 would make every Go test pass, including the broken ones. The two
//! runs share one workspace because staging the pinned SDK and building its std
//! is the expensive part (see `common::make_workspace_hermetic`).

mod common;

use common::{fixture, make_workspace_hermetic, require_go};

/// A `TestMain` package under the pinned SDK: passing tests exit 0 and failing
/// tests exit non-zero, both through the `exitCode` reflection read.
#[tokio::test]
async fn testmain_exit_code_survives_the_pinned_toolchain() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("testmain")?;
    let ws = make_workspace_hermetic(dir)?;

    // Exit 0 must reach heph as success. This run also fails when the
    // reflection read panics because Go renamed the field, and when the link
    // lacks `-X testing.testBinary=1`: the fixture's `TestTestingReportsTrue`
    // fails when `testing.Testing()` is false.
    ws.run("//pass:test@v=host").await?;

    // A failing Go test must fail the target. This catches a reflection read
    // that returns 0: a runner that always exits 0 passes `//pass:test` too.
    let err = ws
        .run("//fail:test@v=host")
        .await
        .err()
        .map(|e| format!("{e:#}"))
        .unwrap_or_default();
    // A non-empty `err` alone proves nothing: a missing target, a broken fixture
    // or a failed compile gives one too. So the two assertions are specific:
    //   - the `--- FAIL:` line says that the test binary ran and the Go test
    //     failed;
    //   - `exit status 1` is the value read from the `exitCode` field.
    assert!(
        err.contains("--- FAIL: TestSumIsDeliberatelyWrong"),
        "expected the Go test's own failure in the error, got: {err}"
    );
    assert!(
        err.contains("exit status 1"),
        "the failing test's exit code must survive the `exitCode` reflection \
         read — a read yielding 0 would report every broken package green. \
         Got: {err}"
    );
    Ok(())
}
