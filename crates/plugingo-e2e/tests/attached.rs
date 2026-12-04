#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! The generated testmain's no-match exit (D16), run as a real Go test binary.
//!
//! A test entrypoint selects one test with `-test.run`. Go's own runner exits 0
//! when that filter matches nothing ("testing: warning: no tests to run"), so a
//! button whose test was renamed away would read as a pass. heph's testmain
//! exits 1 instead, with `heph: -test.run matched no test in <binary>`.
//!
//! The guard reads `os.Args` by hand before `testing.MainStart`, so the cases
//! below are about what Go's `flag` and `testing` would do with the same
//! arguments: it must fail only a run Go would have run nothing in, never one
//! Go accepts. One binary serves every case: building it is the cost.

mod common;

use anyhow::Context as _;
use common::{fixture, make_workspace, require_go};
use std::path::{Path, PathBuf};

/// Copies the test binary out of `build_test`'s artifact into `dir`.
fn extract_test_binary(result: &heph::engine::EResult, dir: &Path) -> anyhow::Result<PathBuf> {
    use std::io::Read as _;

    for artifact in &result.artifacts {
        for entry in artifact.walk()? {
            let entry = entry?;
            if let heph::hartifactcontent::WalkEntryKind::File {
                mut data, x: true, ..
            } = entry.kind
            {
                let mut buf = Vec::new();
                data.read_to_end(&mut buf)?;
                let dest = dir.join("two.test");
                // Written by hand, so it needs the same writable-fd barrier
                // `unpack` gives the rest of the tree (ETXTBSY otherwise).
                hcore::fsutil::write_executable(&dest, &buf)?;
                return Ok(dest);
            }
        }
    }
    anyhow::bail!("no executable artifact in build_test's output")
}

struct Outcome {
    code: Option<i32>,
    stderr: String,
    stdout: String,
}

fn run(bin: &Path, args: &[&str]) -> anyhow::Result<Outcome> {
    let out = std::process::Command::new(bin)
        .args(args)
        .output()
        .with_context(|| format!("run {} {args:?}", bin.display()))?;
    Ok(Outcome {
        code: out.status.code(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
    })
}

const NO_MATCH: &str = "heph: -test.run matched no test in example.com/attached/two";

#[tokio::test]
async fn plugin_go_testmain_no_match_exits_1() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("attached")?;
    let ws = make_workspace(dir)?;
    let result = ws.run("//two:build_test@v=host").await?;
    let tmp = tempfile::tempdir().context("tempdir for the test binary")?;
    let bin = extract_test_binary(&result, tmp.path())?;

    // A filter that matches nothing fails, and says why.
    for args in [
        &["-test.run", "^TestGone$"][..],
        &["-test.run=^TestGone$"],
        &["--test.run", "TestGone"],
        // The value flags before it are skipped with their values.
        &["-test.v", "-test.count", "1", "-test.run", "^TestGone$"],
        // The last -test.run wins.
        &["-test.run", "^TestA$", "-test.run", "^TestGone$"],
        // Benchmarks are not tests: `-test.run` does not select them.
        &["-test.run", "^BenchmarkB$"],
        // The space is rewritten to `_` as testing does; no test is `Test_A`.
        &["-test.run", "Test A"],
    ] {
        let out = run(&bin, args)?;
        assert_eq!(out.code, Some(1), "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(
            out.stderr.contains(NO_MATCH),
            "{args:?}: stderr must name the binary: {}",
            out.stderr
        );
    }

    // Whatever Go would run, runs.
    for args in [
        &["-test.run", "^TestA$"][..],
        &["-test.run", "^TestA$", "-test.v"],
        &["-test.run", "TestGone|^TestB$"],
        // Only the top-level element is matched: TestA exists.
        &["-test.run", "^TestA$/^sub$"],
        &["-test.run", "^TestA$/^gone$"],
        // A `|` inside a group is not a top-level alternative.
        &["-test.run", "^(TestGone|TestB)$"],
        // No filter, or an empty one, runs everything.
        &[],
        &["-test.run="],
        // The benchmark idiom selects no test on purpose.
        &[
            "-test.run",
            "^$",
            "-test.bench",
            ".",
            "-test.benchtime",
            "1x",
        ],
        &["-test.list", ".", "-test.run", "^TestGone$"],
        // Flags end at `--`: what follows is not a filter.
        &["-test.run", "^TestA$", "--", "-test.run", "^TestGone$"],
        // ... and at the first argument that is not a flag.
        &["-test.run", "^TestA$", "positional", "-test.run=^TestGone$"],
    ] {
        let out = run(&bin, args)?;
        assert_eq!(out.code, Some(0), "{args:?}: {}{}", out.stdout, out.stderr);
        assert!(!out.stderr.contains("heph:"), "{args:?}: {}", out.stderr);
    }

    // A pattern that does not compile is left to testing to report.
    let out = run(&bin, &["-test.run", "["])?;
    assert_ne!(out.code, Some(0), "{}{}", out.stdout, out.stderr);
    assert!(!out.stderr.contains("heph:"), "{}", out.stderr);
    assert!(
        out.stderr.contains("invalid regexp"),
        "testing reports the pattern: {}",
        out.stderr
    );
    Ok(())
}
