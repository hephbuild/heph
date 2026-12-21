#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! `-lang` from the module's `go` line (go-early-export spec, PR 1: D1, D8,
//! I2).
//!
//! Every `go.compile` of a package in a module passes `-lang=go<maj>.<min>`
//! from that module's `go` line, `go1.16` when `go.mod` has none. The
//! behavioral proof is Go 1.22's loop-variable change: a closure capturing a
//! `for` loop's variable sees one shared variable under `-lang` below go1.22
//! (`333`) and one per iteration from go1.22 (`012`). The host toolchain is
//! newer than both, so only `-lang` can make the two modules differ.
//!
//! The def's `lang` field is read through `inspect def --json`'s view of the
//! def (`TargetDef` serialized), for the compiles no program output can reach:
//! the generated testmain, and a third-party module.

mod common;

use anyhow::Context as _;
use common::{artifact_bytes, fixture, make_workspace, require_go};
use hcore::events::CacheOutcomeKind;
use hcore::fsutil::TempDir;
use heph::engine::event::{BuildEvent, BuildEventKind};
use heph::engine::{OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use htestkit::Workspace;
use std::path::Path;
use std::sync::Arc;

/// What [`LOOP`] returns under each language.
const PRE_122: &str = "333";
const PER_ITERATION: &str = "012";

/// A Go function body returning the captured loop variables, `333` before
/// go1.22 and `012` from it.
const LOOP: &str = r#"
	var fs []func() int
	for i := 0; i < 3; i++ {
		fs = append(fs, func() int { return i })
	}
	s := ""
	for _, f := range fs {
		s += fmt.Sprint(f())
	}
	return s
"#;

fn write(root: &Path, rel: &str, content: &str) -> anyhow::Result<()> {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    std::fs::write(&path, content).with_context(|| format!("writing {}", path.display()))
}

/// A module `example.com/loopvar` whose `go.mod` has `go <go_line>` (no `go`
/// line when `None`):
/// - `//lib`: `Captured()` runs [`LOOP`]; an internal test and an xtest each
///   run [`LOOP`] in their own file and want `want`;
/// - `//cmd`: a main printing its own [`LOOP`], `/`, then `lib.Captured()`.
fn loopvar_module(go_line: Option<&str>, want: &str) -> anyhow::Result<TempDir> {
    let dir = hcore::fsutil::tempdir().context("tempdir")?;
    let root = dir.path();
    let go = go_line.map(|v| format!("\ngo {v}\n")).unwrap_or_default();
    write(root, "go.mod", &format!("module example.com/loopvar\n{go}"))?;
    write(
        root,
        "lib/lib.go",
        &format!("package lib\n\nimport \"fmt\"\n\nfunc Captured() string {{{LOOP}}}\n"),
    )?;
    write(
        root,
        "lib/lib_test.go",
        &format!(
            "package lib\n\nimport (\n\t\"fmt\"\n\t\"testing\"\n)\n\n\
             func internal() string {{{LOOP}}}\n\n\
             func TestInternal(t *testing.T) {{\n\
             \tif got := internal(); got != {want:?} {{\n\t\tt.Fatalf(\"internal test: got %s, want %s\", got, {want:?})\n\t}}\n\
             \tif got := Captured(); got != {want:?} {{\n\t\tt.Fatalf(\"lib under test: got %s, want %s\", got, {want:?})\n\t}}\n}}\n"
        ),
    )?;
    write(
        root,
        "lib/lib_ext_test.go",
        &format!(
            "package lib_test\n\nimport (\n\t\"fmt\"\n\t\"testing\"\n)\n\n\
             func external() string {{{LOOP}}}\n\n\
             func TestExternal(t *testing.T) {{\n\
             \tif got := external(); got != {want:?} {{\n\t\tt.Fatalf(\"xtest: got %s, want %s\", got, {want:?})\n\t}}\n}}\n"
        ),
    )?;
    write(
        root,
        "cmd/main.go",
        &format!(
            "package main\n\nimport (\n\t\"fmt\"\n\n\t\"example.com/loopvar/lib\"\n)\n\n\
             func captured() string {{{LOOP}}}\n\n\
             func main() {{ fmt.Print(captured() + \"/\" + lib.Captured()) }}\n"
        ),
    )?;
    Ok(dir)
}

/// Run the binary `addr` builds and return what it prints.
async fn run_binary(ws: &Workspace, addr: &str) -> anyhow::Result<String> {
    use std::os::unix::fs::PermissionsExt as _;
    let bytes = artifact_bytes(&*ws.run(addr).await?);
    let dir = tempfile::tempdir()?;
    let bin = dir.path().join("bin");
    std::fs::write(&bin, bytes)?;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755))?;
    let out = std::process::Command::new(&bin)
        .output()
        .with_context(|| format!("running the binary {addr} built"))?;
    anyhow::ensure!(out.status.success(), "{addr}'s binary failed: {out:?}");
    Ok(String::from_utf8(out.stdout)?)
}

/// The `lang` of `addr`'s def, as `inspect def --json` shows it. `None` when
/// the def has no `-lang`.
async fn def_lang(ws: &Workspace, addr: &str) -> anyhow::Result<Option<String>> {
    let def = Arc::clone(&ws.engine)
        .get_def(ws.engine.new_state(), &parse_addr(addr)?)
        .await
        .with_context(|| format!("def of {addr}"))?;
    let json = serde_json::to_value(&*def.target_def)?;
    let raw = json
        .get("raw_def")
        .with_context(|| format!("{addr}: no raw_def in {json}"))?;
    Ok(raw
        .get("lang")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string))
}

/// The module's `go` line decides the language each compile gets: a
/// `go 1.21` main and its lib keep one loop variable, a `go 1.22` pair gets
/// one per iteration. The toolchain (1.27) is the same for both.
#[tokio::test]
async fn lang_follows_module_go_line() -> anyhow::Result<()> {
    require_go!();
    for (line, want) in [("1.21", PRE_122), ("1.22", PER_ITERATION)] {
        let ws = make_workspace(loopvar_module(Some(line), want)?)?;
        let printed = run_binary(&ws, "//cmd:build@v=host").await?;
        assert_eq!(
            printed,
            format!("{want}/{want}"),
            "go {line}: main's loop / lib's loop"
        );
        let lang = format!("go{line}");
        for addr in ["//cmd:build_lib@v=host", "//lib:build_lib@v=host"] {
            assert_eq!(
                def_lang(&ws, addr).await?.as_deref(),
                Some(lang.as_str()),
                "{addr}"
            );
        }
    }
    Ok(())
}

/// The same through `go test`'s three compiles: the internal test package
/// (lib + its `_test.go`), the xtest package and the generated testmain. The
/// Go tests assert the loop semantics themselves, so a wrong `-lang` on either
/// test compile fails `//lib:test`. The testmain's own code has no loop to
/// observe, so its def is read.
#[tokio::test]
async fn lang_follows_module_go_line_in_tests() -> anyhow::Result<()> {
    require_go!();
    for (line, want) in [("1.21", PRE_122), ("1.22", PER_ITERATION)] {
        let ws = make_workspace(loopvar_module(Some(line), want)?)?;
        ws.run("//lib:test@v=host")
            .await
            .with_context(|| format!("go {line}: the tests want {want}"))?;
        let lang = format!("go{line}");
        for addr in [
            "//lib:build_test_lib@v=host",
            "//lib:build_xtest_lib@v=host",
            "//lib:build_testmain_lib@v=host",
        ] {
            assert_eq!(
                def_lang(&ws, addr).await?.as_deref(),
                Some(lang.as_str()),
                "go {line}: {addr}"
            );
        }
    }
    Ok(())
}

/// D1's default: a `go.mod` with no `go` line is go1.16 (cmd/go's
/// `DefaultGoModVersion`), so it builds, with pre-1.22 loop variables.
#[tokio::test]
async fn module_without_go_line_gets_go1_16() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(loopvar_module(None, PRE_122)?)?;
    let printed = run_binary(&ws, "//cmd:build@v=host").await?;
    assert_eq!(printed, format!("{PRE_122}/{PRE_122}"));
    for addr in ["//cmd:build_lib@v=host", "//lib:build_lib@v=host"] {
        assert_eq!(
            def_lang(&ws, addr).await?.as_deref(),
            Some("go1.16"),
            "{addr}"
        );
    }
    Ok(())
}

/// Build `addr` in one request, keeping its events whether it failed or not.
async fn run_collecting(ws: &Workspace, addr: &str) -> (Vec<BuildEvent>, anyhow::Result<()>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    let result = match parse_addr(addr) {
        Ok(a) => Arc::clone(&ws.engine)
            .result_addr(
                Arc::clone(&rs),
                &a,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .map(drop)
            .with_context(|| format!("build {addr}")),
        Err(e) => Err(e),
    };
    drop(rs);
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    (events, result)
}

/// The addresses whose `ResultEnd` carried an error.
fn failed_addrs(events: &[BuildEvent]) -> Vec<String> {
    let mut out: Vec<String> = events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::ResultEnd {
                addr,
                error: Some(_),
                ..
            } => Some(addr.format()),
            _ => None,
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The cache outcomes `addr` had in `events`.
fn outcomes(events: &[BuildEvent], addr: &str) -> Vec<CacheOutcomeKind> {
    events
        .iter()
        .filter_map(|e| match &e.kind {
            BuildEventKind::CacheOutcome {
                addr: a, outcome, ..
            } if a.as_str() == addr => Some(*outcome),
            _ => None,
        })
        .collect()
}

/// Every failure slot's `log.txt`, concatenated: what `heph inspect failure`
/// would show for each target that failed.
async fn failure_logs(ws: &Workspace) -> anyhow::Result<String> {
    let slots = ws.engine.failure_slots();
    slots.writes_drained().await;
    let mut text = String::new();
    let mut stack = vec![slots.root().to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries {
            let path = entry?.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().is_some_and(|n| n == "log.txt") {
                text.push_str(&std::fs::read_to_string(&path)?);
                text.push('\n');
            }
        }
    }
    Ok(text)
}

/// I2: no clamp. A `go` line above the toolchain (1.27) fails the build, and
/// the failure is not cached: a second request fails again, with nothing that
/// failed served from the cache. With `GOTOOLCHAIN=local`, `go list` refuses
/// such a module before any compile runs; wherever it is refused, the
/// refusal names the version.
#[tokio::test]
async fn lang_above_toolchain_fails_uncached() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(loopvar_module(Some("1.99"), PER_ITERATION)?)?;
    const BUILD: &str = "//cmd:build@v=host";

    let (first, result) = run_collecting(&ws, BUILD).await;
    let err = result.err().context("a go 1.99 module must not build")?;
    let failed = failed_addrs(&first);
    assert!(!failed.is_empty(), "no target reported a failure: {err:#}");
    let logs = failure_logs(&ws).await?;
    assert!(
        logs.contains("1.99") || format!("{err:#}").contains("1.99"),
        "the refusal should name the go line's version.\nerror: {err:#}\nlogs:\n{logs}"
    );

    let (second, result) = run_collecting(&ws, BUILD).await;
    anyhow::ensure!(result.is_err(), "the second request built a go 1.99 module");
    assert_eq!(
        failed_addrs(&second),
        failed,
        "the same targets fail the second time"
    );
    let mut reran = false;
    for addr in &failed {
        let seen = outcomes(&second, addr);
        assert!(
            !seen
                .iter()
                .any(|o| matches!(o, CacheOutcomeKind::LocalHit | CacheOutcomeKind::RemoteHit)),
            "{addr} failed, so nothing of it may be served from the cache: {seen:?}"
        );
        reran |= seen.contains(&CacheOutcomeKind::Miss);
    }
    assert!(
        reran,
        "a target that failed was looked up and missed again: {failed:?}"
    );
    Ok(())
}

/// D8: a failed compile's log shows the command it ran, `-lang` included, so
/// a refused language points back at the module's `go` line.
#[tokio::test]
async fn compile_failure_log_shows_lang() -> anyhow::Result<()> {
    require_go!();
    let dir = hcore::fsutil::tempdir().context("tempdir")?;
    write(
        dir.path(),
        "go.mod",
        "module example.com/broken\n\ngo 1.21\n",
    )?;
    write(
        dir.path(),
        "lib/lib.go",
        "package lib\n\nfunc Broken() int { return \"not an int\" }\n",
    )?;
    let ws = make_workspace(dir)?;
    let addr = "//lib:build_lib@v=host";
    let err = ws
        .run(addr)
        .await
        .err()
        .context("a compile with a type error must fail")?;
    let slots = ws.engine.failure_slots();
    slots.writes_drained().await;
    let log_path = slots.slot_dir(&parse_addr(addr)?).join("log.txt");
    let log = std::fs::read_to_string(&log_path)
        .with_context(|| format!("reading {} (error: {err:#})", log_path.display()))?;
    let command = log
        .lines()
        .find(|l| l.starts_with("$ go tool compile"))
        .with_context(|| format!("no `$ go tool compile` line in the log:\n{log}"))?;
    assert!(
        command.contains(" -lang=go1.21"),
        "the compile's command line should carry -lang=go1.21: {command}"
    );
    assert!(
        log.contains("not an int"),
        "the compiler's own diagnostic follows the command:\n{log}"
    );
    Ok(())
}

/// R1: a third-party dependency compiles at **its** module's language, not
/// the main module's. `klauspost/cpuid/v2@v2.2.5`'s `go.mod` says `go 1.15`,
/// the main module `go 1.21`. The module download needs the network, so a
/// network failure skips, as in `build.rs`'s asm test.
#[tokio::test]
async fn third_party_dep_gets_its_module_lang() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("thirdparty_asm")?)?;
    let lib = "//@heph/go/thirdparty/github.com/klauspost/cpuid/v2@v2.2.5:build_lib@v=host";
    match ws.run(lib).await {
        Ok(_) => {}
        Err(e) => {
            let msg = format!("{e:?}").to_lowercase();
            let networky = ["dial", "lookup", "connection", "proxy", "timeout", "tls"]
                .iter()
                .any(|needle| msg.contains(needle));
            if networky {
                eprintln!("skipping third-party lang e2e (module download unavailable): {e:?}");
                return Ok(());
            }
            return Err(e);
        }
    }
    assert_eq!(
        def_lang(&ws, lib).await?.as_deref(),
        Some("go1.15"),
        "{lib}"
    );
    assert_eq!(
        def_lang(&ws, "//:build_lib@v=host").await?.as_deref(),
        Some("go1.21"),
        "the main module keeps its own"
    );
    Ok(())
}
