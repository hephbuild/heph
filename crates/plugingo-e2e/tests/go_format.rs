//! `go_format` (`//pkg:format`) and `go_format_check` (`//pkg:format-check`)
//! when the formatter fails. The fixer is an `in_place` target, so heph writes
//! back the files that it formatted before it failed, and the target still
//! fails. The checker declares no outputs and never writes.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

mod common;

use common::require_go;
use heph::engine::error::{FailureFixes, TargetFailure};
use heph::engine::{OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

/// Unformatted. Its file sorts before the broken one, so the formatter formats
/// it before it fails.
const UNFORMATTED: &str = "package lib\n\nfunc  A()  int {return 1}\n";
const FORMATTED: &str = "package lib\n\nfunc A() int { return 1 }\n";
/// Sorted last, and not Go: `heph-govet -format` fails on it with exit 2.
const BROKEN: &str = "package lib\n\nfunc Broken( {\n";

/// Resolve `addr`, which must fail, and return the failures it recorded.
async fn resolve_failing(
    ws: &htestkit::Workspace,
    addr: &str,
) -> anyhow::Result<(String, Vec<Arc<TargetFailure>>)> {
    let rs = ws.engine.new_state();
    let res = ws
        .engine
        .clone()
        .result_addr(
            rs.clone(),
            &parse_addr(addr)?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await;
    assert!(res.is_err(), "{addr} must fail");
    let error = res.err().map(|e| format!("{e:#}")).unwrap_or_default();
    Ok((error, rs.take_failures()))
}

/// Sets the mtime of `path` far in the past. Otherwise the timestamp granularity
/// of the filesystem could hide a rewrite.
fn age(path: &Path) -> anyhow::Result<SystemTime> {
    let then = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    std::fs::File::options()
        .write(true)
        .open(path)?
        .set_modified(then)?;
    Ok(std::fs::metadata(path)?.modified()?)
}

/// When the formatter fails part-way, heph still writes back what it formatted
/// before that. `a.go` is formatted and the target fails. `lib.go` is already
/// formatted, so it is not rewritten and keeps its mtime.
#[tokio::test]
async fn failure_writes_back_formatted_siblings() -> anyhow::Result<()> {
    require_go!();
    let dir = common::fixture("with_dep")?;
    let lib = dir.path().join("lib");
    std::fs::write(lib.join("a.go"), UNFORMATTED)?;
    std::fs::write(lib.join("z_bad.go"), BROKEN)?;
    let kept = age(&lib.join("lib.go"))?;
    let lib_go = std::fs::read_to_string(lib.join("lib.go"))?;
    let ws = common::make_workspace_tree_govet_cold(dir)?;

    let (error, failures) = resolve_failing(&ws, "//lib:format").await?;

    assert_eq!(
        std::fs::read_to_string(lib.join("a.go"))?,
        FORMATTED,
        "the sibling formatted before the failure is written back: {error}"
    );
    assert_eq!(std::fs::read_to_string(lib.join("z_bad.go"))?, BROKEN);
    assert_eq!(std::fs::read_to_string(lib.join("lib.go"))?, lib_go);
    assert_eq!(
        std::fs::metadata(lib.join("lib.go"))?.modified()?,
        kept,
        "an unchanged file is not rewritten"
    );
    let fixes = failures
        .iter()
        .find(|f| f.addr.format() == "//lib:format")
        .map(|f| f.fixes.clone());
    let Some(Some(FailureFixes::Written { paths, .. })) = fixes else {
        panic!("//lib:format must record its written fixes, got {fixes:?}: {error}");
    };
    assert_eq!(paths, ["lib/a.go"]);
    Ok(())
}

/// golangci-lint's gci and golines, configured in `formatters:`.
const GCI_GOLINES: &str = "version: \"2\"\nlinters:\n  default: standard\nformatters:\n  \
    enable: [gci, golines]\n  settings:\n    gci:\n      sections: [standard, default, localmodule]\n    \
    golines:\n      max-len: 60\n";
/// A third-party import between two of the module's own. Formatting does not
/// type-check, so neither `party` nor `lib/sub` has to exist.
const MAIN_UNGROUPED: &str = "package main\n\nimport (\n\t\"example.com/with_dep/lib\"\n\
    \t\"github.com/third/party\"\n\t\"example.com/with_dep/lib/sub\"\n\t\"fmt\"\n)\n\n\
    func main() {\n\tfmt.Println(lib.Greet(\"world\"), party.X, sub.Y)\n}\n";
/// gci's sections: standard, then default (the third party), then
/// localmodule (both of the module's imports). If gci does not know the module,
/// all three non-std imports share the default section.
const MAIN_GROUPED: &str = "package main\n\nimport (\n\t\"fmt\"\n\n\t\"github.com/third/party\"\n\n\
    \t\"example.com/with_dep/lib\"\n\t\"example.com/with_dep/lib/sub\"\n)\n\n\
    func main() {\n\tfmt.Println(lib.Greet(\"world\"), party.X, sub.Y)\n}\n";
const LONG: &str = "package lib\n\n\
    func Long(aaaaaaaaaa string, bbbbbbbbbb string, cccccccccc string) string { return aaaaaaaaaa }\n";

/// Resolve `addr`, which must succeed.
async fn resolve_ok(ws: &htestkit::Workspace, addr: &str) -> anyhow::Result<()> {
    let rs = ws.engine.new_state();
    ws.engine
        .clone()
        .result_addr(
            rs,
            &parse_addr(addr)?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await
        .map_err(|e| anyhow::anyhow!("{addr}: {e:#}"))?;
    Ok(())
}

/// The module's `formatters:` setting runs golangci-lint's formatters. gci puts
/// the module's own imports in the `localmodule` section, apart from a
/// third-party one in `default`. For that, gci must get the module path from the
/// def, because the sandbox holds no go.mod and no `go`. golines splits a line
/// over `max-len`. Before the fix, the check reports the file.
#[tokio::test]
async fn format_runs_gci_and_golines_from_the_config() -> anyhow::Result<()> {
    require_go!();
    let dir = common::fixture("with_dep")?;
    std::fs::write(dir.path().join(".golangci.yml"), GCI_GOLINES)?;
    let main = dir.path().join("cmd/main.go");
    std::fs::write(&main, MAIN_UNGROUPED)?;
    let long = dir.path().join("lib/long.go");
    std::fs::write(&long, LONG)?;
    let ws = common::make_workspace_tree_govet_cold(dir)?;

    let (error, _) = resolve_failing(&ws, "//cmd:format-check").await?;
    assert!(
        error.contains("main.go"),
        "the check names main.go: {error}"
    );
    assert_eq!(std::fs::read_to_string(&main)?, MAIN_UNGROUPED);

    resolve_ok(&ws, "//cmd:format").await?;
    resolve_ok(&ws, "//lib:format").await?;
    assert_eq!(std::fs::read_to_string(&main)?, MAIN_GROUPED);
    let long = std::fs::read_to_string(&long)?;
    assert!(
        long.contains("func Long(\n") && long.lines().all(|l| l.len() <= 60),
        "golines splits the signature under 60 columns:\n{long}"
    );
    Ok(())
}

/// The checker reports the unformatted file and writes nothing, even though it
/// fails.
#[tokio::test]
async fn check_never_writes() -> anyhow::Result<()> {
    require_go!();
    let dir = common::fixture("with_dep")?;
    let a = dir.path().join("lib/a.go");
    std::fs::write(&a, UNFORMATTED)?;
    let kept = age(&a)?;
    let ws = common::make_workspace_tree_govet_cold(dir)?;

    let (error, failures) = resolve_failing(&ws, "//lib:format-check").await?;

    assert_eq!(
        std::fs::read_to_string(&a)?,
        UNFORMATTED,
        "the check never formats: {error}"
    );
    assert_eq!(std::fs::metadata(&a)?.modified()?, kept);
    assert!(
        failures.iter().all(|f| f.fixes.is_none()),
        "a check has no fixes to write: {:?}",
        failures.iter().map(|f| &f.fixes).collect::<Vec<_>>()
    );
    Ok(())
}
