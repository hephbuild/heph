#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! Split export data (go-early-export spec, PR 2: S, I3, I4, D5, D10).
//!
//! A generated `go.compile` writes its export data to `<pkg>.x` (`-o`, output
//! group `export`) and its object code to `<pkg>.a` (`-linkobj`, group `a`),
//! from one compiler process. A compile or a lint reads a non-std lib's
//! `|export` and a std lib's `|a`; a link reads `|a` of everything. With the
//! engine's group-scoped dep keys, a change that moves only a lib's object
//! code leaves its dependents' compiles cached.

mod common;

use anyhow::Context as _;
use common::{artifact_bytes, artifact_paths, fixture, make_workspace, require_go};
use hcore::events::CacheOutcomeKind;
use hcore::fsutil::TempDir;
use heph::engine::event::{BuildEvent, BuildEventKind};
use heph::engine::{OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use htestkit::Workspace;
use std::path::Path;
use std::sync::Arc;

/// The package path every std lib's address starts with.
const STD_PKG_PREFIX: &str = "@heph/go/std/";

const CPUID_LIB: &str =
    "//@heph/go/thirdparty/github.com/klauspost/cpuid/v2@v2.2.5:build_lib@v=host";

const LIB: &str = "//lib:build_lib@v=host";
const CMD_LIB: &str = "//cmd:build_lib@v=host";
const CMD: &str = "//cmd:build@v=host";

fn write(root: &Path, rel: &str, content: &str) -> anyhow::Result<()> {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("mkdir {}", parent.display()))?;
    }
    std::fs::write(&path, content).with_context(|| format!("writing {}", path.display()))
}

/// `lib/lib.go` with `F`'s body returning `f` and `Version` set to `version`.
/// `F` is not inlinable, so its body is not in the export data; the line it
/// sits on stays the same, so neither are its positions.
fn lib_source(f: u32, version: u32) -> String {
    format!(
        "package lib\n\nimport \"fmt\"\n\nconst Version = {version}\n\n\
         //go:noinline\nfunc F() int {{ return {f} }}\n\n\
         func Describe() string {{ return fmt.Sprint(\"v\", Version) }}\n"
    )
}

/// A module `example.com/split`, linted:
/// - `//lib`: [`lib_source`], an internal test and an xtest;
/// - `//cmd`: a main printing `lib.F()`.
fn split_module() -> anyhow::Result<TempDir> {
    let dir = hcore::fsutil::tempdir().context("tempdir")?;
    let root = dir.path();
    write(root, "go.mod", "module example.com/split\n\ngo 1.21\n")?;
    // Opts the module into linting, so it has `_lint-analyze` targets.
    write(root, ".golangci.yml", "linters:\n  default: standard\n")?;
    write(root, "lib/lib.go", &lib_source(1, 1))?;
    write(
        root,
        "lib/lib_test.go",
        "package lib\n\nimport \"testing\"\n\n\
         func TestF(t *testing.T) {\n\tif F() == 0 {\n\t\tt.Fatal(\"F\")\n\t}\n}\n",
    )?;
    write(
        root,
        "lib/lib_ext_test.go",
        "package lib_test\n\nimport (\n\t\"testing\"\n\n\t\"example.com/split/lib\"\n)\n\n\
         func TestDescribe(t *testing.T) {\n\tif lib.Describe() == \"\" {\n\t\tt.Fatal(\"Describe\")\n\t}\n}\n",
    )?;
    write(
        root,
        "cmd/main.go",
        "package main\n\nimport (\n\t\"fmt\"\n\n\t\"example.com/split/lib\"\n)\n\n\
         func main() { fmt.Print(lib.F()) }\n",
    )?;
    Ok(dir)
}

/// Whether a failure looks like a module download that could not reach the
/// network, as `build.rs`'s asm test decides it.
fn is_network_error(e: &anyhow::Error) -> bool {
    let msg = format!("{e:?}").to_lowercase();
    ["dial", "lookup", "connection", "proxy", "timeout", "tls"]
        .iter()
        .any(|needle| msg.contains(needle))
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

/// Build `addr` in one request, keeping its events.
async fn run_collecting(ws: &Workspace, addr: &str) -> anyhow::Result<Vec<BuildEvent>> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    let result = Arc::clone(&ws.engine)
        .result_addr(
            Arc::clone(&rs),
            &parse_addr(addr)?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await
        .map(drop)
        .with_context(|| format!("build {addr}"));
    drop(rs);
    result?;
    let mut events = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    Ok(events)
}

/// The cache outcomes the target `addr` names had in `events`, whatever its
/// args: the engine reports a lib with the args the provider completed it
/// with (`vp=""`), and these modules have one variant.
fn outcomes(events: &[BuildEvent], addr: &str) -> anyhow::Result<Vec<CacheOutcomeKind>> {
    let want = parse_addr(addr)?;
    let mut out = Vec::new();
    for e in events {
        if let BuildEventKind::CacheOutcome {
            addr: a, outcome, ..
        } = &e.kind
        {
            let got = parse_addr(a)?;
            if got.package == want.package && got.name == want.name {
                out.push(*outcome);
            }
        }
    }
    Ok(out)
}

/// The same engine's state, rebuilt over the same workspace and cache: the
/// user running heph again after an edit.
fn reopen(ws: Workspace) -> anyhow::Result<Workspace> {
    let dir = ws.dir;
    drop(ws.engine);
    make_workspace(dir)
}

/// The member names `go tool pack t` lists in the single file of `addr`'s
/// output group `group`, and that file's bytes.
async fn pack_members(
    ws: &Workspace,
    addr: &str,
    group: &str,
    ext: &str,
) -> anyhow::Result<Vec<String>> {
    let result = ws.run_addr_outputs(addr, &[group]).await?;
    let paths = artifact_paths(&result);
    anyhow::ensure!(
        matches!(paths.as_slice(), [p] if p.extension().is_some_and(|e| e == ext)),
        "{addr}|{group}: one .{ext} file, got {paths:?}"
    );
    let dir = tempfile::tempdir()?;
    let file = dir.path().join(format!("pkg.{ext}"));
    std::fs::write(&file, artifact_bytes(&result))?;
    let out = std::process::Command::new("go")
        .args(["tool", "pack", "t"])
        .arg(&file)
        .output()
        .context("go tool pack t")?;
    anyhow::ensure!(
        out.status.success(),
        "go tool pack t {addr}|{group}: {out:?}"
    );
    Ok(String::from_utf8(out.stdout)?
        .lines()
        .map(str::to_string)
        .collect())
}

/// I3, D5: an asm lib's `.x` is its export data alone (`__.PKGDEF`), and its
/// `.a` the object code, `_go_.o`, plus the members `pack r` added for each
/// assembled `.s`. The module download needs the network, so a network
/// failure skips.
#[tokio::test]
async fn split_archives_hold_export_data_and_object_code() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(fixture("thirdparty_asm")?)?;
    let export = match pack_members(&ws, CPUID_LIB, "export", "x").await {
        Ok(m) => m,
        Err(e) if is_network_error(&e) => {
            eprintln!("skipping split pack e2e (module download unavailable): {e:?}");
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    assert_eq!(export, ["__.PKGDEF"], "the .x is export data only");

    let archive = pack_members(&ws, CPUID_LIB, "a", "a").await?;
    assert!(
        archive.iter().any(|m| m == "_go_.o"),
        "the .a holds the object code: {archive:?}"
    );
    let asm: Vec<_> = archive
        .iter()
        .filter(|m| *m != "_go_.o" && *m != "__.PKGDEF")
        .collect();
    assert!(
        !asm.is_empty(),
        "the .a holds cpuid's assembled objects: {archive:?}"
    );
    Ok(())
}

/// The same package compiled from two homes, so two sandbox roots, writes the
/// same `.x`: export data that named its sandbox would key every dependent on
/// where its dep happened to build.
#[tokio::test]
async fn export_data_is_byte_identical_across_homes() -> anyhow::Result<()> {
    require_go!();
    let mut exports = Vec::new();
    for _ in 0..2 {
        let ws = make_workspace(split_module()?)?;
        exports.push(artifact_bytes(
            &*ws.run_addr_outputs(LIB, &["export"]).await?,
        ));
    }
    assert!(!exports[0].is_empty(), "the compile wrote export data");
    assert!(
        exports[0] == exports[1],
        "the same .x from two homes differs ({} vs {} bytes)",
        exports[0].len(),
        exports[1].len()
    );
    Ok(())
}

/// I4: every generated input naming a lib names the group it reads. A compile
/// reads `export` of a non-std lib and `a` of std; a link reads `a` of
/// everything; a lint reads `a` of std, and of a non-std lib its facts, which
/// hold its types.
#[tokio::test]
async fn every_generated_lib_ref_names_its_group() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(split_module()?)?;
    let consumers = [
        ("//lib:build_lib@v=host", false),
        ("//cmd:build_lib@v=host", false),
        ("//cmd:build@v=host", true),
        ("//lib:build_test_lib@v=host", false),
        ("//lib:build_xtest_lib@v=host", false),
        ("//lib:build_testmain_lib@v=host", false),
        ("//lib:build_test@v=host", true),
        ("//cmd:_lint-analyze@v=host", false),
    ];
    for (addr, link) in consumers {
        let def = Arc::clone(&ws.engine)
            .get_def(ws.engine.new_state(), &parse_addr(addr)?)
            .await
            .with_context(|| format!("def of {addr}"))?;
        let mut libs = 0;
        let mut std = 0;
        for input in &def.target_def.inputs {
            let dep = &input.r#ref.r#ref;
            if !(dep.name.starts_with("build_") && dep.name.ends_with("lib")) {
                continue;
            }
            libs += 1;
            let is_std = dep.package.as_str().starts_with(STD_PKG_PREFIX);
            std += usize::from(is_std);
            let want = if link || is_std { "a" } else { "export" };
            assert_eq!(
                input.r#ref.output.as_deref(),
                Some(want),
                "{addr} reads {}",
                dep.format()
            );
        }
        assert!(libs > 0, "{addr} reads no lib");
        assert!(std > 0, "{addr} reads no std lib (fmt)");
    }
    Ok(())
}

/// D10's cutoff: a change to a body the export data does not carry rebuilds
/// the lib and relinks, and the dependent's compile is a cache hit.
#[tokio::test]
async fn body_only_change_keeps_dependent_compile_cached() -> anyhow::Result<()> {
    require_go!();
    let ws = make_workspace(split_module()?)?;
    assert_eq!(run_binary(&ws, CMD).await?, "1");

    write(ws.dir.path(), "lib/lib.go", &lib_source(2, 1))?;
    let ws = reopen(ws)?;
    let events = run_collecting(&ws, CMD).await?;
    assert_eq!(outcomes(&events, LIB)?, [CacheOutcomeKind::Miss], "{LIB}");
    assert_eq!(
        outcomes(&events, CMD_LIB)?,
        [CacheOutcomeKind::LocalHit],
        "{CMD_LIB}: its dep's .x did not change"
    );
    assert_eq!(outcomes(&events, CMD)?, [CacheOutcomeKind::Miss], "{CMD}");
    assert_eq!(
        run_binary(&ws, CMD).await?,
        "2",
        "the relink took the new object code"
    );
    Ok(())
}

/// The other side of the cutoff: a change to what the lib exports, a
/// constant's value or a new exported function, recompiles its dependent.
#[tokio::test]
async fn exported_change_recompiles_dependent() -> anyhow::Result<()> {
    require_go!();
    let edits = [
        ("an exported constant", lib_source(1, 2)),
        (
            "a new exported function",
            format!("{}\nfunc G() int {{ return 3 }}\n", lib_source(1, 1)),
        ),
    ];
    for (what, source) in edits {
        let ws = make_workspace(split_module()?)?;
        run_collecting(&ws, CMD).await?;

        write(ws.dir.path(), "lib/lib.go", &source)?;
        let ws = reopen(ws)?;
        let events = run_collecting(&ws, CMD).await?;
        assert_eq!(
            outcomes(&events, LIB)?,
            [CacheOutcomeKind::Miss],
            "{what}: {LIB}"
        );
        assert_eq!(
            outcomes(&events, CMD_LIB)?,
            [CacheOutcomeKind::Miss],
            "{what}: {CMD_LIB} reads the lib's export data, which changed"
        );
    }
    Ok(())
}

/// A binary over split archives links and runs on every platform: an asm lib
/// (cpuid) and `golang.org/x/sys/unix`, whose `cgo_import_dynamic` on darwin
/// lives in the object code, not the export data. Runs in `ci-go-smoke`. The
/// module download needs the network, so a network failure skips.
#[tokio::test]
async fn split_binary_with_asm_and_x_sys_links() -> anyhow::Result<()> {
    require_go!();
    let dir = fixture("thirdparty_asm")?;
    write(
        dir.path(),
        "cmd/main.go",
        "package main\n\nimport (\n\t\"fmt\"\n\n\t\"github.com/klauspost/cpuid/v2\"\n\t\"golang.org/x/sys/unix\"\n)\n\n\
         func main() { fmt.Print(unix.Getpid() > 0, \" \", cpuid.CPU.LogicalCores >= 0) }\n",
    )?;
    let ws = make_workspace(dir)?;
    let printed = match run_binary(&ws, CMD).await {
        Ok(p) => p,
        Err(e) if is_network_error(&e) => {
            eprintln!("skipping split link smoke (module download unavailable): {e:?}");
            return Ok(());
        }
        Err(e) => return Err(e),
    };
    assert_eq!(printed, "true true");
    Ok(())
}
