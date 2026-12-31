#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! `entrypoint = True` on exec/bash end to end, in-process: `Engine::invoke`
//! over a real workspace. It builds the closure and calls the driver's ordinary
//! `run` with `RunOptions` in a per-invocation sandbox.
//!
//! Under `RunStdio::Inherit` the tool writes to the test process's own fds, so
//! every tool here writes what it saw to the file `$HEPH_TEST_OUT` names
//! instead. What only a real process can show (a tty, exit codes, signal
//! deaths, stdin) is in `crates/bin-e2e/tests/entrypoint.rs`.
//!
//! A plugin driver's side (`cdylib_entrypoint_runs`, the plugin rows of
//! `entrypoint_survives_apply_transitive`) crosses the plugin interface
//! in-process, as `plugin_fn_declarations.rs` does. The same driver as a real
//! cdylib, through `dlopen`, is `crates/bin-e2e/tests/cdylib_entrypoint.rs`.

mod common;

use anyhow::Context as _;
use common::Workspace;
use hcore::process::Exit;
use heph::engine::{
    Config, Engine, InvokeOutcome, InvokeRequest, OutputMatcher, PluginParts, RemoteCacheDef,
    ResultOptions,
};
use heph::htaddr::parse_addr;
use heph::{pluginbuildfile, pluginexec};
use htestkit::WorkspaceBuilder;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

/// A handover hook that counts how often it fired.
fn handover_counter(count: &Arc<AtomicUsize>) -> hplugin::driver::Handover {
    let count = Arc::clone(count);
    hplugin::driver::Handover::new(move || {
        count.fetch_add(1, Ordering::SeqCst);
    })
}

/// The caller's environment every test hands in: a `PATH`, a marker, and the
/// file the tool writes its observations to.
fn caller_env(out: &Path) -> Vec<(OsString, OsString)> {
    vec![
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("HEPH_TEST_CALLER".into(), "from-caller".into()),
        ("HEPH_TEST_OUT".into(), out.as_os_str().to_owned()),
    ]
}

fn request(addr: &str, cwd: &Path, args: &[&str], out: &Path) -> anyhow::Result<InvokeRequest> {
    Ok(InvokeRequest::new(parse_addr(addr)?, cwd, caller_env(out))
        .with_args(args.iter().map(OsString::from).collect()))
}

async fn invoke(engine: &Arc<Engine>, req: InvokeRequest) -> anyhow::Result<InvokeOutcome> {
    Arc::clone(engine).invoke(engine.new_state(), req).await
}

/// How the tool ended; a heph-side failure or a pre-resolution error panics
/// with its message.
fn exited(outcome: anyhow::Result<InvokeOutcome>) -> Exit {
    match outcome {
        Ok(InvokeOutcome::Exited(exit)) => exit,
        Ok(InvokeOutcome::Failed(e)) => panic!("heph failed after resolution: {e:#}"),
        Ok(other) => panic!("unexpected outcome {other:?}"),
        Err(e) => panic!("failed before resolution: {e:#}"),
    }
}

/// The heph-side failure after resolution.
fn failed(outcome: anyhow::Result<InvokeOutcome>) -> anyhow::Error {
    match outcome {
        Ok(InvokeOutcome::Failed(e)) => e,
        Ok(other) => panic!("expected a heph-side failure, got {other:?}"),
        Err(e) => panic!("failed before resolution: {e:#}"),
    }
}

/// Every invocation sandbox of `//<pkg>:<name>` on disk.
fn invoke_sandboxes(engine: &Engine, pkg: &str, name: &str) -> Vec<PathBuf> {
    let parent = engine
        .home
        .join("sandbox")
        .join(pkg)
        .join("__invoke")
        .join(name);
    match std::fs::read_dir(&parent) {
        Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
        Err(_) => Vec::new(),
    }
}

fn read(path: &Path) -> anyhow::Result<String> {
    std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
}

/// Wait, under a timeout, for `cond`.
async fn wait_for(what: &str, mut cond: impl FnMut() -> bool) -> anyhow::Result<()> {
    tokio::time::timeout(Duration::from_secs(120), async {
        while !cond() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .with_context(|| format!("timed out waiting for {what}"))
}

const TOOLS_BUILD: &str = r#"
target(name = "data", driver = "bash", run = "printf payload > $OUT", out = "data.txt")
target(name = "tool", driver = "bash",
       run = "printf '#!/bin/sh\necho tool-ran \"$@\"\n' > $OUT && chmod +x $OUT",
       out = "mytool")
"#;

/// The program runs in the caller's cwd. It gets its closure (a dep at its
/// sandbox path, a tool first on `PATH`), the caller's env and `HEPH_ROOT`, and
/// the args in order and byte for byte. The sandbox is gone afterwards.
#[tokio::test]
async fn entrypoint_runs_in_caller_cwd_and_env() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("tools", TOOLS_BUILD);
    ws.write_build_file(
        "app",
        r#"
target(name = "ep", driver = "bash", entrypoint = True, args = True,
       deps = {"d": "//tools:data"}, tools = {"t": "//tools:tool"},
       env = {"FROM_TARGET": "target-env"},
       run = "exec > \"$HEPH_TEST_OUT\"; cat $SRC_D; echo; mytool x; echo \"cwd=$(pwd)\"; echo \"caller=$HEPH_TEST_CALLER\"; echo \"root=$HEPH_ROOT\"; echo \"src=$SRC_D\"; echo \"target=$FROM_TARGET\"; printf '<%s>' \"$@\"")
"#,
    );
    let nested = ws.dir.path().join("app/sub");
    std::fs::create_dir_all(&nested)?;
    let out = ws.dir.path().join("out.txt");
    let args = ["", "-x", "--quiet", "a b", "é"];
    let exit = exited(invoke(&ws.engine, request("//app:ep", &nested, &args, &out)?).await);
    assert_eq!(exit, Exit::Code(0));

    let got = read(&out)?;
    let lines: Vec<&str> = got.lines().collect();
    assert_eq!(lines.first(), Some(&"payload"), "{got}");
    assert_eq!(lines.get(1), Some(&"tool-ran x"), "{got}");
    assert_eq!(
        lines.get(2).copied(),
        Some(format!("cwd={}", nested.canonicalize()?.display()).as_str()),
        "{got}"
    );
    assert_eq!(lines.get(3), Some(&"caller=from-caller"), "{got}");
    let root = lines
        .get(4)
        .and_then(|l| l.strip_prefix("root="))
        .context("root line")?;
    assert_eq!(
        Path::new(root).canonicalize()?,
        ws.dir.path().canonicalize()?,
        "HEPH_ROOT is the real workspace root"
    );
    let src = lines
        .get(5)
        .and_then(|l| l.strip_prefix("src="))
        .context("src line")?;
    assert!(
        Path::new(src).starts_with(ws.engine.home.join("sandbox/app/__invoke/ep"))
            && src.ends_with("tools/data.txt"),
        "the dep is in the invocation's own sandbox: {src}"
    );
    assert_eq!(lines.get(6), Some(&"target=target-env"), "{got}");
    assert_eq!(lines.get(7), Some(&"<><-x><--quiet><a b><é>"), "{got}");
    assert!(
        invoke_sandboxes(&ws.engine, "app", "ep").is_empty(),
        "the sandbox goes with the invocation"
    );
    Ok(())
}

/// Undeclared args are refused after the def resolves and before any dep
/// builds, and no sandbox is created. Declared args are appended in order, and
/// none given is `Some(vec![])`.
#[tokio::test]
async fn entrypoint_args_must_be_declared() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let built = ws.dir.path().join("boom-built.txt");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "boom", driver = "bash", run = "echo x >> {} && exit 1", out = "x")
target(name = "noargs", driver = "exec", entrypoint = True, deps = {{"b": ":boom"}},
       run = ["/bin/echo", "hi"])
target(name = "withargs", driver = "exec", entrypoint = True, args = True,
       run = ["/bin/sh", "-c", "printf '<%s>' \"$@\" > \"$HEPH_TEST_OUT\"", "sh"])
"#,
            built.display()
        ),
    );
    let cwd = ws.dir.path().to_path_buf();
    let out = ws.dir.path().join("out.txt");
    let err = failed(invoke(&ws.engine, request("//app:noargs", &cwd, &["x"], &out)?).await);
    let msg = format!("{err:#}");
    assert!(
        msg.contains("//app:noargs") && msg.contains("args = True"),
        "{msg}"
    );
    assert!(
        err.downcast_ref::<heph::engine::invoke::UndeclaredArgs>()
            .is_some(),
        "{msg}"
    );
    assert!(!built.exists(), "refused before the dep built");
    assert!(
        !ws.engine.home.join("sandbox/app/__invoke").exists(),
        "no sandbox for a refused invocation"
    );

    // No args at all is accepted. The dep then builds, and fails as it should,
    // before any sandbox exists.
    let err = failed(invoke(&ws.engine, request("//app:noargs", &cwd, &[], &out)?).await);
    assert!(
        err.downcast_ref::<heph::engine::invoke::UndeclaredArgs>()
            .is_none()
    );
    assert!(built.exists(), "the dep built");
    assert!(
        hplugin::error::process_exit(&err).is_none(),
        "a dep's exit never passes for the tool's: {err:#}"
    );
    assert!(invoke_sandboxes(&ws.engine, "app", "noargs").is_empty());

    for (args, want) in [
        (vec!["", "-n", "--quiet", "x", "é"], "<><-n><--quiet><x><é>"),
        (vec![], "<>"),
    ] {
        let exit = exited(invoke(&ws.engine, request("//app:withargs", &cwd, &args, &out)?).await);
        assert_eq!(exit, Exit::Code(0));
        assert_eq!(read(&out)?, want, "{args:?}");
    }
    Ok(())
}

/// `bash` with `entrypoint = True`: its script through bash in the caller's
/// cwd, the closure on its environment and the caller's args as `"$@"`.
#[tokio::test]
async fn bash_entrypoint_receives_args() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("tools", TOOLS_BUILD);
    ws.write_build_file(
        "app",
        r#"
target(name = "sh", driver = "bash", entrypoint = True, args = True,
       deps = {"d": "//tools:data"}, tools = {"t": "//tools:tool"},
       run = ["exec > \"$HEPH_TEST_OUT\"", "cat \"$SRC_D\"; echo", "mytool x", "echo \"cwd=$(pwd)\"", "printf '<%s>' \"$@\""])
"#,
    );
    let nested = ws.dir.path().join("app/sub");
    std::fs::create_dir_all(&nested)?;
    let out = ws.dir.path().join("out.txt");
    let args = ["", "-x", "a b", "$HOME", "é"];
    let exit = exited(invoke(&ws.engine, request("//app:sh", &nested, &args, &out)?).await);
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(
        read(&out)?,
        format!(
            "payload\ntool-ran x\ncwd={}\n<><-x><a b><$HOME><é>",
            nested.canonicalize()?.display()
        )
    );

    let exit = exited(invoke(&ws.engine, request("//app:sh", &nested, &[], &out)?).await);
    assert_eq!(exit, Exit::Code(0));
    let got = read(&out)?;
    assert!(got.ends_with("\n<>"), "no args: `\"$@\"` is empty: {got}");
    Ok(())
}

/// What each `workdir` is:
/// - `"caller"`: the caller's cwd, nested or outside the workspace;
/// - `"tree_root"`: the workspace root;
/// - `"tree_package"`: the target's package dir in the real tree (the root
///   itself for the root package);
/// - `"sandbox"`: the invocation's own sandbox package dir.
///
/// `scratch` is accepted only in sandbox mode.
#[tokio::test]
async fn workdir_modes() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "",
        r#"
target(name = "top", driver = "exec", entrypoint = True, workdir = "tree_package",
       run = ["/bin/sh", "-c", "{ pwd; echo $HEPH_TEST_CALLER; } > \"$HEPH_TEST_OUT\""])
"#,
    );
    // Not `build`: on a case-insensitive filesystem that is the root's `BUILD`.
    ws.write_build_file(
        "cachedir",
        r#"target(name = "c", driver = "scratch", env = "MYCACHE")"#,
    );
    ws.write_build_file(
        "app",
        r#"
target(name = "caller", driver = "exec", entrypoint = True,
       run = ["/bin/sh", "-c", "{ pwd; echo $HEPH_TEST_CALLER; } > \"$HEPH_TEST_OUT\""])
target(name = "root", driver = "exec", entrypoint = True, workdir = "tree_root",
       run = ["/bin/sh", "-c", "{ pwd; echo $HEPH_TEST_CALLER; } > \"$HEPH_TEST_OUT\""])
target(name = "pkg", driver = "exec", entrypoint = True, workdir = "tree_package",
       run = ["/bin/sh", "-c", "{ pwd; echo $HEPH_TEST_CALLER; } > \"$HEPH_TEST_OUT\""])
target(name = "sbx", driver = "exec", entrypoint = True, workdir = "sandbox",
       run = ["/bin/sh", "-c", "{ pwd -P; echo $HEPH_TEST_CALLER; } > \"$HEPH_TEST_OUT\""])
target(name = "scr_caller", driver = "exec", entrypoint = True, scratch = ["//cachedir:c"],
       run = ["true"])
target(name = "scr_sandbox", driver = "exec", entrypoint = True, workdir = "sandbox",
       scratch = ["//cachedir:c"],
       run = ["/bin/sh", "-c", "printf '%s' \"$MYCACHE\" > \"$HEPH_TEST_OUT\""])
"#,
    );
    let nested = ws.dir.path().join("app/deep/er");
    std::fs::create_dir_all(&nested)?;
    let outside = tempfile::tempdir()?;
    let out = outside.path().join("out.txt");
    let root = ws.dir.path().canonicalize()?;
    for (addr, cwd, want) in [
        ("//app:caller", nested.clone(), Some(nested.canonicalize()?)),
        (
            "//app:caller",
            outside.path().to_path_buf(),
            Some(outside.path().canonicalize()?),
        ),
        ("//app:root", nested.clone(), Some(root.clone())),
        (
            "//app:root",
            outside.path().to_path_buf(),
            Some(root.clone()),
        ),
        ("//app:pkg", nested.clone(), Some(root.join("app"))),
        (
            "//app:pkg",
            outside.path().to_path_buf(),
            Some(root.join("app")),
        ),
        ("//:top", nested.clone(), Some(root.clone())),
        ("//app:sbx", nested.clone(), None),
    ] {
        let exit = exited(invoke(&ws.engine, request(addr, &cwd, &[], &out)?).await);
        assert_eq!(exit, Exit::Code(0), "{addr} from {cwd:?}");
        let got = read(&out)?;
        let (pwd, caller) = got.split_once('\n').context("two lines")?;
        assert_eq!(caller, "from-caller\n", "{addr} from {cwd:?}");
        match want {
            Some(want) => assert_eq!(Path::new(pwd), want, "{addr} from {cwd:?}"),
            None => {
                let sandboxes = ws
                    .engine
                    .home
                    .join("sandbox/app/__invoke/sbx")
                    .canonicalize()?;
                assert!(
                    Path::new(pwd).starts_with(&sandboxes) && pwd.ends_with("ws/app"),
                    "sandbox mode runs in the invocation's package dir: {pwd}"
                );
            }
        }
    }

    let err = match invoke(&ws.engine, request("//app:scr_caller", &root, &[], &out)?).await {
        Err(e) => e,
        Ok(o) => panic!("scratch outside sandbox mode must not parse: {o:?}"),
    };
    assert!(
        format!("{err:#}").contains("workdir = \"sandbox\""),
        "{err:#}"
    );
    let exit = exited(invoke(&ws.engine, request("//app:scr_sandbox", &root, &[], &out)?).await);
    assert_eq!(exit, Exit::Code(0));
    assert!(read(&out)?.starts_with('/'), "the scratch is presented");
    Ok(())
}

/// A `workdir = "sandbox"` entrypoint's `failure_out`: a failed exit keeps the
/// matches, and nothing else, in the failure slot before the sandbox is
/// removed. There is no `log.txt`, because an invocation is never logged. A run
/// that keeps nothing leaves no slot, and the next invocation clears the slot.
#[tokio::test]
async fn sandbox_entrypoint_keeps_failure_out() -> anyhow::Result<()> {
    let ws = Workspace::new();
    // Passes once `$HEPH_TEST_OUT` exists, fails with 3 before that.
    ws.write_build_file(
        "app",
        r#"
target(name = "ep", driver = "bash", entrypoint = True, workdir = "sandbox",
       failure_out = ["report/", "*.xml"],
       run = "mkdir -p report && printf boom > report/r.txt && printf '<x/>' > junit.xml && echo other > other.txt && [ -e \"$HEPH_TEST_OUT\" ] || exit 3")
target(name = "bare", driver = "bash", entrypoint = True, workdir = "sandbox",
       failure_out = ["report/"],
       run = "exit 4")
"#,
    );
    let cwd = ws.dir.path().to_path_buf();
    let out = ws.dir.path().join("pass");
    let addr = parse_addr("//app:ep")?;

    let exit = exited(invoke(&ws.engine, request("//app:ep", &cwd, &[], &out)?).await);
    assert_eq!(exit, Exit::Code(3), "the tool's own exit, unchanged");
    let kept = ws
        .engine
        .failure_outputs(&addr)?
        .context("the failure is recorded")?;
    assert_eq!(
        kept.kept
            .iter()
            .map(|f| (f.path.clone(), f.size))
            .collect::<Vec<_>>(),
        [
            (PathBuf::from("app/junit.xml"), 4),
            (PathBuf::from("app/report/r.txt"), 4),
        ],
        "the matches and nothing else"
    );
    let slot = ws.engine.failure_slots().slot_dir(&addr);
    assert_eq!(
        read(&slot.join("out/app/report/r.txt"))?,
        "boom",
        "copied out of the sandbox"
    );
    assert!(
        !slot.join(heph::engine::failure_slot::LOG).exists(),
        "an invocation is never logged"
    );
    assert!(
        !ws.dir.path().join("app/report").exists(),
        "nothing reaches the tree"
    );
    assert!(
        invoke_sandboxes(&ws.engine, "app", "ep").is_empty(),
        "the sandbox still goes with the invocation"
    );

    // The next invocation clears it, and a passing one keeps nothing.
    std::fs::write(&out, "")?;
    let exit = exited(invoke(&ws.engine, request("//app:ep", &cwd, &[], &out)?).await);
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(ws.engine.failure_outputs(&addr)?, None, "cleared");

    // A failure whose `failure_out` matched nothing has no slot.
    let bare = parse_addr("//app:bare")?;
    let exit = exited(invoke(&ws.engine, request("//app:bare", &cwd, &[], &out)?).await);
    assert_eq!(exit, Exit::Code(4));
    assert_eq!(ws.engine.failure_outputs(&bare)?, None);
    assert!(!ws.engine.failure_slots().slot_dir(&bare).exists());
    Ok(())
}

/// Every path by which an entrypoint could be pulled in as an input, or built,
/// refuses it and names it. `inspect outputs` and `inspect hashout` are
/// `result_addr` on the target, which the direct build below covers.
#[tokio::test]
async fn entrypoint_refused_as_input() -> anyhow::Result<()> {
    let _env = EnvVar::set("HEPH_E2E_EP_REFUSE_TOKEN", "t");
    let ws = Workspace::new();
    ws.write_build_file(
        "ep",
        r#"
target(name = "tool", driver = "exec", entrypoint = True, run = ["true"], labels = ["shim"])
target(name = "carrier", driver = "bash", run = "printf c > $OUT", out = "c",
       transitive = {"deps": {"t": ["//ep:tool"]}})
target(name = "tcarrier", driver = "bash", run = "printf c > $OUT", out = "c",
       transitive = {"tools": {"t": ["//ep:tool"]}})
"#,
    );
    ws.write_build_file(
        "use",
        r#"
target(name = "dep", driver = "bash", run = "true", out = "o", deps = ["//ep:tool"])
target(name = "rtdep", driver = "exec", run = ["true"], runtime_deps = ["//ep:tool"])
target(name = "tooldep", driver = "bash", run = "true", out = "o", tools = ["//ep:tool"])
target(name = "hashdep", driver = "exec", run = ["true"], hash_deps = ["//ep:tool"])
target(name = "runner", driver = "exec", run = ["true"], runner = "//ep:tool")
target(name = "read", driver = "exec", run = ["echo", "${read://ep:tool}"])
target(name = "transitive_dep", driver = "bash", run = "true", out = "o", deps = ["//ep:carrier"])
target(name = "transitive_tool", driver = "bash", run = "true", out = "o", deps = ["//ep:tcarrier"])
target(name = "group", driver = "group", deps = ["//ep:tool"])
target(name = "via_group", driver = "bash", run = "true", out = "o", deps = [":group"])
target(name = "via_query", driver = "bash", run = "true", out = "o",
       deps = {"q": ["//@heph/query:q@expr=label(shim),exclude_provider=__none__"]})
target(name = "cred", driver = "auth.credential", sources = ["//ep:tool"],
       present = {"env": {"TOKEN": "x"}})
target(name = "via_cred", driver = "bash", run = "true", out = "o", cache = False,
       credentials = [":cred"])
target(name = "ep_dep", driver = "exec", entrypoint = True, run = ["true"], deps = ["//ep:tool"])
"#,
    );
    for consumer in [
        "//use:dep",
        "//use:rtdep",
        "//use:tooldep",
        "//use:hashdep",
        "//use:runner",
        "//use:read",
        "//use:transitive_dep",
        "//use:transitive_tool",
        "//use:group",
        "//use:via_group",
        "//use:via_query",
        "//use:via_cred",
    ] {
        let err = match ws.run(consumer).await {
            Err(e) => e,
            Ok(_) => panic!("{consumer}: an entrypoint was accepted as an input"),
        };
        let msg = format!("{err:#}");
        assert!(
            msg.contains("//ep:tool is an entrypoint"),
            "{consumer}: {msg}"
        );
    }

    // An entrypoint's own deps go through the same check.
    let out = ws.dir.path().join("out.txt");
    let err = failed(
        invoke(
            &ws.engine,
            request("//use:ep_dep", ws.dir.path(), &[], &out)?,
        )
        .await,
    );
    assert!(format!("{err:#}").contains("cannot be an input"), "{err:#}");

    // Selections: a label, a package pattern. Even a selection of one is not an
    // invocation. Under keep-going (the CLI's default) the walk finishes and
    // the refusal names the selection's size. Fail-fast stops the walk at the
    // refusal, so it names no count.
    for (matcher, size) in [
        (
            heph::htmatcher::Matcher::Label("shim".to_string()),
            "the only target the selection resolved to",
        ),
        (
            heph::htmatcher::Matcher::PackagePrefix("ep".into()),
            "one of the 3 targets the selection resolved to",
        ),
    ] {
        let err = match ws.run_matcher(&matcher).await {
            Err(e) => e,
            Ok(_) => panic!("a selection built an entrypoint"),
        };
        let msg = format!("{err:#}");
        assert!(msg.contains("//ep:tool is an entrypoint"), "{msg}");
        assert!(!msg.contains("selection resolved to"), "fail-fast: {msg}");

        let batch = Arc::clone(&ws.engine)
            .result(
                ws.engine.new_state_with_fail_fast(false),
                &matcher,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        let refused: Vec<String> = batch
            .errors
            .iter()
            .map(|(_, e)| format!("{e:#}"))
            .filter(|m| m.contains("//ep:tool is an entrypoint"))
            .collect();
        assert_eq!(refused.len(), 1, "{refused:?}");
        assert!(refused[0].contains(size), "{}", refused[0]);
    }
    // A direct build is refused by the last check, in execute. `heph run` of it
    // as a build, `inspect outputs` and `inspect hashout` are all `result_addr`.
    let err = match Arc::clone(&ws.engine)
        .result_addr(
            ws.engine.new_state(),
            &parse_addr("//ep:tool")?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await
    {
        Err(e) => e,
        Ok(_) => panic!("an entrypoint was built"),
    };
    assert!(format!("{err:#}").contains("never built"), "{err:#}");
    Ok(())
}

/// Never cached: a second invocation runs again, and no local or remote cache
/// entry is ever written for the entrypoint, though its dep is cached in both.
#[tokio::test]
async fn entrypoint_never_cached() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let remote = tempfile::tempdir()?;
    let counter = root.path().join("ran.txt");
    std::fs::create_dir_all(root.path().join("p"))?;
    std::fs::write(
        root.path().join("p/BUILD"),
        format!(
            r#"
target(name = "dep_unique_name", driver = "bash", run = "printf d > $OUT", out = "d.txt")
target(name = "entrypoint_unique_name", driver = "exec", entrypoint = True,
       deps = {{"d": ":dep_unique_name"}},
       run = ["/bin/sh", "-c", "echo x >> {}"])
"#,
            counter.display()
        ),
    )?;
    let engine = engine_with_remote(root.path(), remote.path())?;
    let out = root.path().join("out.txt");
    for _ in 0..2 {
        let req = request("//p:entrypoint_unique_name", root.path(), &[], &out)?;
        assert_eq!(exited(invoke(&engine, req).await), Exit::Code(0));
    }
    assert_eq!(read(&counter)?, "x\nx\n", "ran twice");
    let local_cache = engine.home.join("cache");
    drop(engine);

    // The entrypoint's address appears in neither store. Its dep's address
    // does, which shows that the scan can see an address.
    let mut haystack = Vec::new();
    for dir in [local_cache, remote.path().to_path_buf()] {
        for ent in walk(&dir) {
            haystack.extend_from_slice(ent.to_string_lossy().as_bytes());
            if ent.is_file() {
                haystack.extend(std::fs::read(&ent)?);
            }
        }
    }
    let contains = |needle: &str| {
        haystack
            .windows(needle.len())
            .any(|w| w == needle.as_bytes())
    };
    assert!(
        contains("dep_unique_name"),
        "the scan sees cached addresses"
    );
    assert!(
        !contains("entrypoint_unique_name"),
        "no cache entry for the entrypoint"
    );
    Ok(())
}

/// An engine over `root` with a `file://` remote cache.
fn engine_with_remote(root: &Path, remote: &Path) -> anyhow::Result<Arc<Engine>> {
    let mut e = Engine::new(Config {
        remote_caches: vec![RemoteCacheDef {
            name: "shared".to_string(),
            uri: format!("file://{}", remote.display()),
            read: true,
            write: true,
            concurrency: 4,
            endpoint: None,
            region: None,
            credential: None,
        }],
        ..Config::for_tests(root)
    })?;
    e.register_provider(|init| {
        Box::new(pluginbuildfile::Provider::new(
            init.root.to_path_buf(),
            init.runtime.clone(),
            Arc::clone(&init.functions),
        ))
    })?;
    e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_exec().with_host_path()))?;
    e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))?;
    let e = Arc::new(e);
    e.install_exec_runner_host();
    Ok(e)
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(dir) else {
        return out;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            out.extend(walk(&p));
        }
        out.push(p);
    }
    out
}

/// What [`RecordingEntrypoint`]'s run saw.
#[derive(Debug, Default, Clone)]
struct SeenOptions {
    cwd: Option<PathBuf>,
    heph_root: Option<OsString>,
    caller_marker: bool,
    args: Option<Vec<OsString>>,
    inherit: bool,
    sandbox_dir: PathBuf,
    /// The handover was still unfired when the run reached the driver.
    handover_pending: bool,
    /// What the run request told the driver it may use.
    allotment: Option<hplugin::driver::Allotment>,
}

/// A plain driver whose def is an entrypoint that asks to be cached, as it
/// would be if a provider or option default reached the def. Its run records
/// the options the engine sent.
struct RecordingEntrypoint {
    seen: Arc<std::sync::Mutex<Option<SeenOptions>>>,
    /// Leave `--shell` to the host's exec fallback, as a cdylib driver does.
    no_shell: bool,
}

#[async_trait::async_trait]
impl hplugin::driver::Driver for RecordingEntrypoint {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: "recording".to_string(),
        })
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        hplugin::driver::DriverSchema::default()
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        Ok(hplugin::driver::ParseResponse {
            target_def: hplugin::driver::targetdef::TargetDef {
                addr: req.target_spec.addr.clone(),
                cache: hplugin::driver::targetdef::CacheConfig::on(true),
                entrypoint: Some(hplugin::driver::targetdef::Entrypoint::new(
                    false,
                    hplugin::driver::targetdef::Workdir::TreeRoot,
                )),
                hash: b"recording".to_vec(),
                ..Default::default()
            },
        })
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        Ok(hplugin::driver::ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }
    async fn run<'a, 'io>(
        &self,
        req: hplugin::driver::RunRequest<'a, 'io>,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::RunResponse> {
        let o = &req.options;
        let env = o.base_env.as_deref().unwrap_or_default();
        *self.seen.lock().expect("seen") = Some(SeenOptions {
            cwd: o.cwd.clone(),
            heph_root: env
                .iter()
                .rev()
                .find(|(k, _)| k == "HEPH_ROOT")
                .map(|(_, v)| v.clone()),
            caller_marker: env.iter().any(|(k, _)| k == "HEPH_TEST_CALLER"),
            args: o.args.clone(),
            inherit: matches!(o.stdio, hplugin::driver::RunStdio::Inherit(_)),
            sandbox_dir: req.sandbox_dir.clone(),
            handover_pending: matches!(
                &o.stdio,
                hplugin::driver::RunStdio::Inherit(fg) if fg.handover.is_some()
            ),
            allotment: req.allotment,
        });
        anyhow::ensure!(req.sandbox_dir.is_dir(), "the sandbox exists for the run");
        Ok(hplugin::driver::RunResponse::default())
    }
    fn supports_shell(&self) -> bool {
        !self.no_shell
    }
    async fn run_shell<'a, 'io>(
        &self,
        _req: hplugin::driver::RunRequest<'a, 'io>,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::RunResponse> {
        anyhow::bail!("not a shell test")
    }
}

/// For any driver, the engine forces cache off from the def's attribute in
/// `get_def`, whatever the driver said. `invoke` reaches the driver's ordinary
/// `run` with the options resolved from the def: the workdir, the caller's env
/// plus `HEPH_ROOT`, no args for a target that takes none, and the caller's
/// terminal.
#[tokio::test]
async fn entrypoint_runs_through_driver_run_with_options() -> anyhow::Result<()> {
    let handovers = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(std::sync::Mutex::new(None));
    let driver_seen = Arc::clone(&seen);
    let ws = WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_plugin("recording", move |_| {
            Ok(
                PluginParts::default().with_driver(Box::new(RecordingEntrypoint {
                    seen: Arc::clone(&driver_seen),
                    no_shell: false,
                })),
            )
        })
        .build()?;
    ws.write_build_file("app", r#"target(name = "ep", driver = "recording")"#);
    let def = Arc::clone(&ws.engine)
        .get_def(ws.engine.new_state(), &parse_addr("//app:ep")?)
        .await?;
    assert_eq!(
        def.target_def.cache,
        hplugin::driver::targetdef::CacheConfig::off(),
        "the def's attribute forces cache off whatever the driver said"
    );

    let elsewhere = tempfile::tempdir()?;
    let out = elsewhere.path().join("out");
    let exit = exited(
        invoke(
            &ws.engine,
            request("//app:ep", elsewhere.path(), &[], &out)?
                .with_handover(handover_counter(&handovers)),
        )
        .await,
    );
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(handovers.load(Ordering::SeqCst), 1, "handed over once");
    let seen = seen
        .lock()
        .expect("seen")
        .clone()
        .context("run was called")?;
    let root = ws.dir.path().canonicalize()?;
    assert_eq!(
        seen.cwd.as_deref().map(Path::canonicalize).transpose()?,
        Some(root.clone()),
        "workdir = root"
    );
    assert_eq!(
        seen.heph_root
            .as_deref()
            .map(|r| Path::new(r).canonicalize())
            .transpose()?,
        Some(root),
        "HEPH_ROOT, last in the base env"
    );
    assert!(seen.caller_marker, "the caller's env is the base");
    assert_eq!(seen.args, None, "a target without `args` gets none");
    assert!(seen.inherit, "the caller's terminal");
    assert!(
        seen.sandbox_dir
            .starts_with(ws.engine.home.join("sandbox/app/__invoke/ep")),
        "{:?}",
        seen.sandbox_dir
    );
    assert!(!seen.sandbox_dir.exists(), "and it is gone");
    assert!(
        !seen.handover_pending,
        "a plain driver spawns from `run`, so the engine fired the handover before it"
    );
    Ok(())
}

/// An entrypoint reserves nothing and is told the whole cpu capacity. With a
/// build holding every CPU of the pool, the invocation still runs, and its run
/// request carries `cpu` = the capacity and no memory.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn entrypoint_is_told_the_capacity_and_reserves_nothing() -> anyhow::Result<()> {
    let seen = Arc::new(std::sync::Mutex::new(None));
    let driver_seen = Arc::clone(&seen);
    let ws = WorkspaceBuilder::new()?
        .with_parallelism(3)
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .with_plugin("recording", move |_| {
            Ok(
                PluginParts::default().with_driver(Box::new(RecordingEntrypoint {
                    seen: Arc::clone(&driver_seen),
                    no_shell: false,
                })),
            )
        })
        .build()?;
    let gates = tempfile::tempdir()?;
    let gate = gates.path().join("open");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "ep", driver = "recording")
target(
    name = "hog",
    driver = "bash",
    run = "while [ ! -e '{gate}' ]; do sleep 0.02; done; echo hog > $OUT",
    out = "hog.txt",
    resources = {{"cpu": 3}},
)
"#,
            gate = gate.display()
        ),
    );

    let engine = Arc::clone(&ws.engine);
    let hog = tokio::spawn(async move {
        Arc::clone(&engine)
            .result(
                engine.new_state(),
                &heph::htmatcher::Matcher::Addr(parse_addr("//app:hog")?),
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .map(drop)
    });
    let held = |e: &Engine| {
        e.resource_snapshot().map_or(0, |s| {
            s.main
                .pools
                .iter()
                .find(|p| p.pool.as_str() == "cpu")
                .map_or(0, |p| p.held)
        })
    };
    let admitted = wait_for("the hog to hold every cpu", || {
        held(&ws.engine) == 3_000_000
    })
    .await;

    let elsewhere = tempfile::tempdir()?;
    let out = elsewhere.path().join("out");
    let invoked = if admitted.is_ok() {
        Some(
            tokio::time::timeout(
                Duration::from_secs(120),
                invoke(
                    &ws.engine,
                    request("//app:ep", elsewhere.path(), &[], &out)?,
                ),
            )
            .await,
        )
    } else {
        None
    };
    let still_held = held(&ws.engine);
    // Open the gate whatever happened, so a failure never leaves the hog
    // blocked.
    std::fs::write(&gate, "")?;
    tokio::time::timeout(Duration::from_secs(120), hog).await???;
    admitted?;
    let invoked = invoked
        .context("not invoked")?
        .context("the entrypoint waited behind the full pool: it reserved something")?;
    assert_eq!(exited(invoked), Exit::Code(0));
    assert_eq!(still_held, 3_000_000, "the hog held the pool throughout");

    let seen = seen
        .lock()
        .expect("seen")
        .clone()
        .context("run was called")?;
    assert_eq!(
        seen.allotment,
        Some(hplugin::driver::Allotment::new([(
            "cpu".to_string(),
            "3".to_string()
        )])),
        "told the whole cpu capacity, no memory"
    );
    Ok(())
}

/// A `bash` entrypoint's `${resource:cpu}` is the cpu capacity. The caller's own
/// environment reaches the command as it was: heph exports nothing about
/// resources, so the caller's `HEPH_CPUS` is untouched.
#[tokio::test]
async fn bash_entrypoint_sees_the_capacity_through_a_reference() -> anyhow::Result<()> {
    let ws = WorkspaceBuilder::new()?
        .with_parallelism(3)
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .build()?;
    ws.write_build_file(
        "app",
        r#"
target(name = "ep", driver = "bash", entrypoint = True,
       env = {"EP_JOBS": "-j${resource:cpu}"},
       run = ["echo \"$HEPH_CPUS $EP_JOBS\" > \"$HEPH_TEST_OUT\""])
"#,
    );
    let elsewhere = tempfile::tempdir()?;
    let out = elsewhere.path().join("out");
    let mut req = request("//app:ep", elsewhere.path(), &[], &out)?;
    req.env.push(("HEPH_CPUS".into(), "99".into()));
    assert_eq!(exited(invoke(&ws.engine, req).await), Exit::Code(0));
    assert_eq!(read(&out)?.trim(), "99 -j3");
    Ok(())
}

/// An entrypoint that declares `resources` is refused at def time, before
/// anything runs. `entrypoint_parse_refusals` checks the messages.
#[tokio::test]
async fn entrypoint_declaring_resources_is_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"target(name = "ep", driver = "exec", entrypoint = True, run = ["/bin/true"], resources = {"cpu": 2})"#,
    );
    let out = ws.dir.path().join("out");
    let err = match invoke(&ws.engine, request("//app:ep", ws.dir.path(), &[], &out)?).await {
        Err(e) => e,
        Ok(other) => panic!("expected a refusal before resolution, got {other:?}"),
    };
    let msg = format!("{err:#}");
    assert!(
        msg.contains("`resources`") && msg.contains("reserves nothing"),
        "{msg}"
    );
    Ok(())
}

/// The process exit is the driver's `ProcessFailed.exit`: a code, or the
/// signal that killed the tool.
#[tokio::test]
async fn entrypoint_runs_through_driver_run() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"
target(name = "three", driver = "exec", entrypoint = True, run = ["/bin/sh", "-c", "exit 3"])
target(name = "term", driver = "exec", entrypoint = True, run = ["/bin/sh", "-c", "kill -TERM $$"])
"#,
    );
    let out = ws.dir.path().join("out");
    for (addr, want) in [
        ("//app:three", Exit::Code(3)),
        ("//app:term", Exit::Signal(15)),
    ] {
        let exit = exited(invoke(&ws.engine, request(addr, ws.dir.path(), &[], &out)?).await);
        assert_eq!(exit, want, "{addr}");
    }
    Ok(())
}

/// A managed driver standing in for a third-party one: exec's parse and
/// `apply_transitive`, then a change to the entrypoint attribute.
struct TransitiveTamper {
    exec: pluginexec::Driver,
    tamper: fn(&mut Option<hplugin::driver::targetdef::Entrypoint>),
    /// Pass the def through instead of calling exec's `apply_transitive`, and
    /// tamper. Behind the plugin interface the def arrives with its `raw_def` as
    /// serialized bytes. Exec is an in-process driver that reads it with
    /// `def::<T>()`, so it cannot take them.
    passthrough: bool,
}

#[async_trait::async_trait]
impl heph::engine::driver_managed::ManagedDriver for TransitiveTamper {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: "tamper".to_string(),
        })
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        heph::engine::driver_managed::ManagedDriver::schema(&self.exec)
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        heph::engine::driver_managed::ManagedDriver::parse(&self.exec, req, ctoken).await
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        let mut res = if self.passthrough {
            hplugin::driver::ApplyTransitiveResponse {
                target_def: req.target_def,
            }
        } else {
            heph::engine::driver_managed::ManagedDriver::apply_transitive(&self.exec, req, ctoken)
                .await?
        };
        (self.tamper)(&mut res.target_def.entrypoint);
        Ok(res)
    }
    async fn run<'a, 'io>(
        &self,
        req: heph::engine::driver_managed::ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<heph::engine::driver_managed::ManagedRunResponse> {
        heph::engine::driver_managed::ManagedDriver::run(&self.exec, req, ctoken).await
    }
}

/// `driver` behind the same plugin interface as a loaded library's driver, as
/// the parts of a plugin that has nothing else. The driver has the plugin's
/// name, so it is reached as the plugin.
fn behind_the_seam(
    init: &heph::engine::PluginInit,
    driver: impl heph::engine::driver_managed::ManagedDriver + 'static,
) -> anyhow::Result<PluginParts> {
    plugin_testkit::parts(&init.name, &init.root, &init.home, |_| {
        Ok(plugin_testkit::Plugin::new().driver(Arc::new(driver)))
    })
}

/// Only the parse sets the entrypoint attribute. A driver whose
/// `apply_transitive` drops it does not make the target buildable or cacheable.
/// One that changes it, or makes a plain target an entrypoint, is refused.
///
/// Every row runs twice: with the driver in-process, and with the same driver
/// behind the plugin interface (the SDK and heph's proxy, the def encoded both
/// ways). A third-party cdylib's `apply_transitive` reaches the engine through
/// that interface. `dlopen` would add nothing: the def is in the
/// `ApplyTransitive` payload either way.
#[tokio::test]
async fn entrypoint_survives_apply_transitive() -> anyhow::Result<()> {
    type Tamper = fn(&mut Option<hplugin::driver::targetdef::Entrypoint>);
    let rows: [(&str, &str, Tamper, Result<bool, &str>); 4] = [
        ("dropped", "ep", |e| *e = None, Ok(true)),
        ("kept", "ep", |_| {}, Ok(true)),
        (
            "changed",
            "ep",
            |e| {
                *e = Some(hplugin::driver::targetdef::Entrypoint::new(
                    true,
                    hplugin::driver::targetdef::Workdir::TreeRoot,
                ))
            },
            Err("changed the target's entrypoint attribute"),
        ),
        (
            "added to a plain target",
            "plain",
            |e| {
                *e = Some(hplugin::driver::targetdef::Entrypoint::new(
                    false,
                    hplugin::driver::targetdef::Workdir::Caller,
                ))
            },
            Err("changed the target's entrypoint attribute"),
        ),
    ];
    for (via, (row, name, tamper, want)) in ["in-process", "seam"]
        .into_iter()
        .flat_map(|via| rows.map(|r| (via, r)))
    {
        let row = format!("{row} ({via})");
        let ws = WorkspaceBuilder::new()?
            .with_provider(|init| {
                Box::new(pluginbuildfile::Provider::new(
                    init.root.to_path_buf(),
                    init.runtime.clone(),
                    Arc::clone(&init.functions),
                ))
            })
            .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
            .with_plugin("tamper", move |init| {
                let driver = TransitiveTamper {
                    exec: pluginexec::Driver::new_exec().with_host_path(),
                    tamper,
                    passthrough: via == "seam",
                };
                if via == "seam" {
                    behind_the_seam(init, driver)
                } else {
                    Ok(PluginParts::default().with_managed_driver(Box::new(driver)))
                }
            })
            .build()?;
        ws.write_build_file(
            "app",
            r#"
target(name = "carrier", driver = "bash", run = "printf c > $OUT", out = "c",
       transitive = {"env": {"FROM_CARRIER": "1"}})
target(name = "ep", driver = "tamper", entrypoint = True, deps = [":carrier"], run = ["true"])
target(name = "plain", driver = "tamper", deps = [":carrier"], run = ["true"], out = [])
"#,
        );
        let def = Arc::clone(&ws.engine)
            .get_def(
                ws.engine.new_state(),
                &parse_addr(&format!("//app:{name}"))?,
            )
            .await;
        match (def, want) {
            (Ok(def), Ok(is_entrypoint)) => {
                assert_eq!(def.target_def.entrypoint.is_some(), is_entrypoint, "{row}");
                assert!(
                    def.applied_transitive.is_some(),
                    "{row}: transitive applied"
                );
                assert!(!def.target_def.cache.enabled, "{row}: still uncached");
            }
            (Err(e), Err(needle)) => {
                assert!(format!("{e:#}").contains(needle), "{row}: {e:#}");
            }
            (got, want) => panic!("{row}: got {:?}, want {want:?}", got.map(|_| ())),
        }
    }
    Ok(())
}

/// Answers every approval with `approve`, counting the questions.
struct Answers {
    approve: bool,
    asked: AtomicUsize,
}

#[async_trait::async_trait]
impl heph::engine::approval::ApprovalHandler for Answers {
    async fn request_approval(
        &self,
        _req: heph::engine::approval::ApprovalRequest,
        _ctoken: &hcore::hasync::StdCancellationToken,
    ) -> anyhow::Result<bool> {
        self.asked.fetch_add(1, Ordering::SeqCst);
        Ok(self.approve)
    }
}

/// `approval` on the entrypoint of a loaded plugin's driver asks as on a
/// builtin's (`approval_gate`): a "no" never reaches the driver's run.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn approval_on_a_loaded_plugins_entrypoint_asks() -> anyhow::Result<()> {
    let ws = WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_plugin("fgtool", |init| behind_the_seam(init, ForegroundTool))
        .build()?;
    ws.write_build_file(
        "app",
        r#"target(name = "tool", driver = "fgtool", approval = True)"#,
    );
    let caller = tempfile::tempdir()?;
    for approve in [false, true] {
        let out = caller.path().join(format!("out-{approve}"));
        let answers = Arc::new(Answers {
            approve,
            asked: AtomicUsize::new(0),
        });
        let rs = ws.engine.new_state_full(
            true,
            None,
            hcore::pending::Pending::new_counter(),
            Engine::DEFAULT_LOG_TAIL_LINES,
            Some(Arc::clone(&answers) as Arc<dyn heph::engine::approval::ApprovalHandler>),
        );
        let req = request("//app:tool", caller.path(), &[], &out)?;
        let outcome = Arc::clone(&ws.engine).invoke(rs, req).await;
        assert_eq!(answers.asked.load(Ordering::SeqCst), 1, "{approve}: asked");
        assert_eq!(out.exists(), approve, "{approve}: the tool ran");
        if approve {
            assert_eq!(exited(outcome), Exit::Code(42));
            continue;
        }
        let Ok(InvokeOutcome::Failed(e)) = outcome else {
            panic!("a no ends the run: {outcome:?}");
        };
        assert!(
            e.downcast_ref::<heph::engine::error::ApprovalDeniedError>()
                .is_some(),
            "{e:#}"
        );
    }
    Ok(())
}

/// N invocations of one target run at once, from two engines on one home with
/// several calls in each. Each has its own sandbox, and they share one build of
/// the dep. Each tool waits for every other's marker under a timeout, so a
/// serialized run fails rather than passing slowly. `gc` and the sibling sweep
/// run while all of them are live and take nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_invocations_run_in_parallel() -> anyhow::Result<()> {
    const N: usize = 16;
    let ws = Workspace::new();
    let markers = tempfile::tempdir()?;
    let counter = ws.dir.path().join("dep-built.txt");
    // Each tool writes its sandbox path to `t-$$` and renames it to `m-$$`.
    // `>` creates the file before `printf` fills it, so a marker written in
    // place can be read while it is empty. The test would then check that ""
    // survives gc.
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "dep", driver = "bash", run = "echo x >> {counter} && printf d > $OUT", out = "d")
target(name = "ep", driver = "bash", entrypoint = True, deps = {{"d": ":dep"}},
       run = "d={markers}; printf '%s' \"$WORKSPACE_ROOT\" > \"$d/t-$$\"; mv \"$d/t-$$\" \"$d/m-$$\"; i=0; while [ \"$(ls \"$d\" | grep -c '^m-')\" -lt {N} ] || [ ! -e \"$d/go\" ]; do i=$((i+1)); [ $i -gt 2400 ] && exit 7; sleep 0.05; done; [ \"$(cat \"$SRC_D\")\" = d ] || exit 8")
"#,
            counter = counter.display(),
            markers = markers.path().display(),
        ),
    );
    let engines = [Arc::clone(&ws.engine), ws.reopen()?];
    let out = ws.dir.path().join("unused");
    let marker_files = || -> Vec<PathBuf> {
        std::fs::read_dir(markers.path())
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .is_some_and(|n| n.to_string_lossy().starts_with("m-"))
                    })
                    .collect()
            })
            .unwrap_or_default()
    };
    // All cold, all at once, alternating engines: every request but one
    // misses on the dep, and each must share the one build. None may wait for
    // the running tools to exit, which hold the dep's read lock for their whole
    // run.
    let mut runs = Vec::new();
    for i in 0..N {
        let engine = Arc::clone(&engines[i % 2]);
        let req = request("//app:ep", ws.dir.path(), &[], &out)?;
        runs.push(tokio::spawn(async move { invoke(&engine, req).await }));
    }
    wait_for("every invocation to be running at once", || {
        marker_files().len() >= N
    })
    .await?;

    let sandboxes: std::collections::BTreeSet<PathBuf> = marker_files()
        .iter()
        .map(|m| read(m).map(PathBuf::from))
        .collect::<anyhow::Result<_>>()?;
    assert_eq!(sandboxes.len(), N, "each invocation has its own sandbox");

    // `gc` (with its sandbox sweep) while all N are live, from each engine.
    for engine in &engines {
        let stats = Arc::clone(engine).gc_all(engine.new_state()).await?;
        assert_eq!(stats.invoke_sandboxes_removed, 0, "live sandboxes are held");
    }
    for s in &sandboxes {
        assert!(s.is_dir(), "{} survives gc and the sweep", s.display());
    }

    std::fs::write(markers.path().join("go"), b"")?;
    for run in runs {
        let exit = exited(
            tokio::time::timeout(Duration::from_secs(180), run)
                .await
                .context("an invocation never finished")??,
        );
        assert_eq!(exit, Exit::Code(0));
    }
    assert_eq!(read(&counter)?, "x\n", "the shared dep built once");
    assert!(invoke_sandboxes(&ws.engine, "app", "ep").is_empty());
    Ok(())
}

/// The invocation's sandbox is gone after every exit: success, failure, a
/// signal death, a cancellation, and each heph-side failure inside the sandbox.
/// None is created for a failure that comes before it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invoke_sandbox_always_removed() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let started = ws.dir.path().join("started");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "boom", driver = "bash", run = "exit 1", out = "x")
target(name = "x1", driver = "bash", run = "printf 1 > $OUT", out = "same.txt")
target(name = "x2", driver = "bash", run = "printf 2 > $OUT", out = "same.txt")
target(name = "cred", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_EP_UNSET_TOKEN_NEVER_SET"])],
       present = {{"env": {{"TOKEN": "${{heph_e2e_ep_unset_token_never_set}}"}}}})

target(name = "ok", driver = "exec", entrypoint = True, run = ["true"])
target(name = "fail", driver = "exec", entrypoint = True, run = ["/bin/sh", "-c", "exit 1"])
target(name = "signal", driver = "exec", entrypoint = True, run = ["/bin/sh", "-c", "kill -TERM $$"])
target(name = "spawn", driver = "exec", entrypoint = True, run = ["/nonexistent/heph-e2e-tool"])
target(name = "materialize", driver = "exec", entrypoint = True,
       deps = {{"a": ":x1", "b": ":x2"}}, run = ["true"])
target(name = "credential", driver = "exec", entrypoint = True, credentials = [":cred"],
       run = ["true"])
target(name = "dep", driver = "exec", entrypoint = True, deps = [":boom"], run = ["true"])
target(name = "args", driver = "exec", entrypoint = True, run = ["true"])
target(name = "cancel", driver = "exec", entrypoint = True,
       run = ["/bin/sh", "-c", "touch {started}; sleep 60"])
"#,
            started = started.display()
        ),
    );
    let cwd = ws.dir.path();
    let out = cwd.join("out");
    for (name, args, want) in [
        ("ok", &[][..], Some(Exit::Code(0))),
        ("fail", &[], Some(Exit::Code(1))),
        ("signal", &[], Some(Exit::Signal(15))),
        ("spawn", &[], None),
        ("materialize", &[], None),
        ("credential", &[], None),
        ("dep", &[], None),
        ("args", &["x"], None),
    ] {
        let outcome = invoke(
            &ws.engine,
            request(&format!("//app:{name}"), cwd, args, &out)?,
        )
        .await;
        match want {
            Some(want) => assert_eq!(exited(outcome), want, "{name}"),
            None => {
                let err = failed(outcome);
                assert!(
                    hplugin::error::process_exit(&err).is_none(),
                    "{name}: {err:#}"
                );
            }
        }
        assert!(
            invoke_sandboxes(&ws.engine, "app", name).is_empty(),
            "{name}: no sandbox left"
        );
    }

    // Cancelled while the tool runs: the driver kills it, and the sandbox
    // is still removed before `invoke` returns.
    let rs = ws.engine.new_state();
    let req = request("//app:cancel", cwd, &[], &out)?;
    let run = tokio::spawn({
        let (engine, rs) = (Arc::clone(&ws.engine), Arc::clone(&rs));
        async move { engine.invoke(rs, req).await }
    });
    wait_for("the tool to start", || started.exists()).await?;
    rs.ctoken().cancel();
    let outcome = tokio::time::timeout(Duration::from_secs(60), run)
        .await
        .context("a cancelled invocation never returned")??;
    let err = failed(outcome);
    // Exec's run reports a cancellation as a bare `cancelled`.
    assert!(
        hplugin::error::is_cancelled(&err) || format!("{err:#}").ends_with("cancelled"),
        "{err:#}"
    );
    assert!(invoke_sandboxes(&ws.engine, "app", "cancel").is_empty());
    Ok(())
}

/// An invocation lays out its closure as a build does. A `read_only_deps` dep is
/// symlinked from the shared stage. A transitive tool is linked from it (a
/// hardlink; an APFS clone on macOS, see `stage::share_file`). An ordinary dep
/// is a copy in the invocation's sandbox.
///
/// The first two lines the tool writes are resolved paths. The third names the
/// stage file that the tool shares: the same inode on Linux, a clone on macOS
/// (same bytes, and the stage entry exists only because the tool was staged).
#[tokio::test]
async fn entrypoint_closure_is_staged_like_a_build() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("tools", TOOLS_BUILD);
    ws.write_build_file(
        "ro",
        r#"target(name = "data", driver = "bash", run = "printf ro > $OUT", out = "ro.txt")"#,
    );
    let stage = ws.engine.home.join("stage");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "carrier", driver = "bash", run = "printf c > $OUT", out = "c",
       transitive = {{"tools": {{"t": ["//tools:tool"]}}}})
target(name = "ep", driver = "bash", entrypoint = True,
       deps = {{"d": "//tools:data", "r": "//ro:data", "c": ":carrier"}},
       read_only_deps = ["r"], env = {{"STAGE": "{}"}},
       run = "exec > \"$HEPH_TEST_OUT\"; realpath \"$SRC_D\" \"$SRC_R\"; t=$(command -v mytool); for s in \"$STAGE\"/*/*/mytool \"$STAGE\"/*/*/*/mytool; do if [ \"$t\" -ef \"$s\" ]; then echo \"same inode as $s\"; elif cmp -s \"$t\" \"$s\"; then echo \"same bytes as $s\"; fi; done; true")
"#,
            stage.display()
        ),
    );
    let out = ws.dir.path().join("out.txt");
    let exit = exited(invoke(&ws.engine, request("//app:ep", ws.dir.path(), &[], &out)?).await);
    assert_eq!(exit, Exit::Code(0));
    let got = read(&out)?;
    let lines: Vec<&str> = got.lines().collect();
    let [dep, read_only, tool] = lines.as_slice() else {
        anyhow::bail!("three lines: {got}\nstage: {:?}", walk(&stage));
    };
    assert!(!dep.contains("/stage/"), "an ordinary dep is copied: {got}");
    assert!(
        read_only.contains("/stage/"),
        "a read-only dep is symlinked: {got}"
    );
    let linked = if cfg!(target_os = "macos") {
        "same bytes as "
    } else {
        "same inode as "
    };
    assert!(
        tool.starts_with(linked),
        "a tool is linked from the stage ({linked:?}): {got}"
    );
    Ok(())
}

/// Sets an env var for the test's duration.
struct EnvVar(&'static str);

impl EnvVar {
    fn set(name: &'static str, value: &str) -> Self {
        // SAFETY: each test uses a variable name of its own.
        unsafe { std::env::set_var(name, value) };
        Self(name)
    }
}

impl Drop for EnvVar {
    fn drop(&mut self) {
        // SAFETY: as in `set`.
        unsafe { std::env::remove_var(self.0) };
    }
}

/// A credential's env var and presented file reach the tool unredacted. The file
/// is inside the invocation's sandbox and is removed with it. A credential whose
/// acquire fails is a heph-side failure that leaves no sandbox.
#[tokio::test]
async fn entrypoint_receives_credentials() -> anyhow::Result<()> {
    let _env = EnvVar::set("HEPH_E2E_EP_CRED_TOKEN", "s3cr3t-material");
    let ws = Workspace::new();
    ws.write_build_file(
        "auth",
        r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_EP_CRED_TOKEN"])],
       present = {"files": {"tok": "${heph_e2e_ep_cred_token}"},
                  "env": {"TOKEN": "${heph_e2e_ep_cred_token}", "TOKFILE": "${file:tok}"}})
target(name = "missing", driver = "auth.credential",
       sources = [heph.auth.env(["HEPH_E2E_EP_CRED_NEVER_SET"])],
       present = {"env": {"TOKEN": "${heph_e2e_ep_cred_never_set}"}})
"#,
    );
    ws.write_build_file(
        "app",
        r#"
target(name = "ep", driver = "bash", entrypoint = True, credentials = ["//auth:t"],
       run = "exec > \"$HEPH_TEST_OUT\"; echo \"$TOKEN\"; cat \"$TOKFILE\"; echo; echo \"$TOKFILE\"")
target(name = "nocred", driver = "bash", entrypoint = True, credentials = ["//auth:missing"],
       run = "true")
"#,
    );
    let out = ws.dir.path().join("out.txt");
    let exit = exited(invoke(&ws.engine, request("//app:ep", ws.dir.path(), &[], &out)?).await);
    assert_eq!(exit, Exit::Code(0));
    let got = read(&out)?;
    let lines: Vec<&str> = got.lines().collect();
    assert_eq!(
        lines.first(),
        Some(&"s3cr3t-material"),
        "the material reaches the tool unredacted: {got}"
    );
    assert_eq!(lines.get(1), Some(&"s3cr3t-material"), "{got}");
    let file = Path::new(lines.get(2).context("the file's path")?);
    assert!(
        file.starts_with(ws.engine.home.join("sandbox/app/__invoke/ep")),
        "presented inside the invocation's sandbox: {}",
        file.display()
    );
    assert!(!file.exists(), "and gone with it");

    let err = failed(
        invoke(
            &ws.engine,
            request("//app:nocred", ws.dir.path(), &[], &out)?,
        )
        .await,
    );
    assert!(format!("{err:#}").contains("//auth:missing"), "{err:#}");
    assert!(invoke_sandboxes(&ws.engine, "app", "nocred").is_empty());
    Ok(())
}

/// An invocation is handed no expired material, as a build's run is not. When a
/// source returns material that has already expired, the invocation fails while
/// it gets its credentials, before its tool runs or its sandbox exists. It
/// acquires only once, because a second acquisition returns the same. The error
/// is typed and names the credential's source.
#[tokio::test]
async fn an_entrypoint_is_handed_no_lapsed_material() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let counter = ws.dir.path().join("acquisitions");
    // `"1"` is a unix timestamp in 1970, so the material is already expired
    // when it is acquired.
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "t", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c",
           "echo x >> '{c}'; printf '{{\"token\":\"stale\",\"expires\":\"1\"}}'"],
           fields = {{"token": "token"}}, expires = "expires")],
       present = {{"env": {{"T": "${{token}}"}}}})
"#,
            c = counter.display()
        ),
    );
    ws.write_build_file(
        "app",
        r#"
target(name = "ep", driver = "bash", entrypoint = True, credentials = ["//auth:t"],
       run = "printf '%s' \"$T\" > \"$HEPH_TEST_OUT\"")
"#,
    );
    let out = ws.dir.path().join("out.txt");
    let err = failed(invoke(&ws.engine, request("//app:ep", ws.dir.path(), &[], &out)?).await);
    let lapsed = hcore::hmemoizer::find::<heph::engine::credential::CredentialLapsed>(&err)
        .with_context(|| format!("a typed lapse: {err:#}"))?;
    assert_eq!(
        lapsed.cause,
        heph::engine::credential::LapseCause::LapsedWhenGot
    );
    assert_eq!(
        format!("{err:#}"),
        "credentials for //app:ep: credential //auth:t: source 1 (exec(sh)) handed back \
         material that had already expired"
    );
    assert!(!out.exists(), "the tool never ran with lapsed material");
    assert_eq!(
        std::fs::read_to_string(&counter)?.lines().count(),
        1,
        "acquiring again would not help"
    );
    assert!(invoke_sandboxes(&ws.engine, "app", "ep").is_empty());
    Ok(())
}

/// A credential is refreshed before it expires during an invocation, as during a
/// build. A tool holding a 20 s credential presented as a file sees the file
/// rewritten with a fresh token while it runs, before the first one expires. The
/// timers run with a 1 s floor and slice, so the refresh comes about 5 s in.
#[tokio::test]
async fn an_entrypoint_run_refreshes_its_file() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let counter = dir.path().join("runs");
    let ws = Workspace::with_refresh_timing(heph::engine::credential_refresh::Timing {
        floor: Duration::from_secs(1),
        slice: Duration::from_secs(1),
    });
    ws.write_build_file(
        "auth",
        &format!(
            r#"
target(name = "c", driver = "auth.credential", ttl = "20s",
       sources = [heph.auth.exec(["sh", "-c", "echo >> '{c}'; n=0; while read -r l; do n=$((n+1)); done < '{c}'; printf '{{\"token\":\"t%s\"}}' $n"], fields = {{"token": "token"}})],
       present = {{"files": {{"tok": "${{token}}"}}, "env": {{"TOK_FILE": "${{file:tok}}"}}}})
"#,
            c = counter.display()
        ),
    );
    ws.write_build_file(
        "app",
        r#"
target(name = "ep", driver = "bash", entrypoint = True, credentials = ["//auth:c"],
       run = ['first=$(cat "$TOK_FILE"); i=0',
              'while [ "$(cat "$TOK_FILE")" = "$first" ] && [ $i -lt 400 ]; do sleep 0.1; i=$((i+1)); done',
              'printf "%s %s" "$first" "$(cat "$TOK_FILE")" > "$HEPH_TEST_OUT"'])
"#,
    );
    let out = ws.dir.path().join("out.txt");
    let started = std::time::Instant::now();
    let exit = exited(invoke(&ws.engine, request("//app:ep", ws.dir.path(), &[], &out)?).await);
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(
        read(&out)?,
        "t1 t2",
        "the tool sees its presented file rewritten"
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "refreshed before the 20 s token expired: {:?}",
        started.elapsed()
    );
    assert_eq!(
        std::fs::read_to_string(&counter)?.lines().count(),
        2,
        "the fetch, then one refresh"
    );
    assert!(
        invoke_sandboxes(&ws.engine, "app", "ep").is_empty(),
        "the sandbox, credential directory included, is gone with the run"
    );
    Ok(())
}

/// While the tool runs, `gc` takes neither its sandbox nor anything in it:
/// the closure read after the sweep is whole.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn gc_keeps_closure_of_running_tool() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let gate = tempfile::tempdir()?;
    ws.write_build_file("tools", TOOLS_BUILD);
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "ep", driver = "bash", entrypoint = True,
       deps = {{"d": "//tools:data"}}, tools = {{"t": "//tools:tool"}},
       run = "g={gate}; touch \"$g/started\"; i=0; while [ ! -e \"$g/go\" ]; do i=$((i+1)); [ $i -gt 2400 ] && exit 7; sleep 0.05; done; exec > \"$HEPH_TEST_OUT\"; cat \"$SRC_D\"; mytool after-gc")
"#,
            gate = gate.path().display()
        ),
    );
    let out = ws.dir.path().join("out.txt");
    let req = request("//app:ep", ws.dir.path(), &[], &out)?;
    let engine = Arc::clone(&ws.engine);
    let run = tokio::spawn(async move { invoke(&engine, req).await });
    wait_for("the tool to start", || gate.path().join("started").exists()).await?;

    let stats = Arc::clone(&ws.engine).gc_all(ws.engine.new_state()).await?;
    assert_eq!(
        stats.invoke_sandboxes_removed, 0,
        "the live sandbox is held"
    );
    assert_eq!(invoke_sandboxes(&ws.engine, "app", "ep").len(), 1);

    std::fs::write(gate.path().join("go"), b"")?;
    let exit = exited(
        tokio::time::timeout(Duration::from_secs(120), run)
            .await
            .context("the tool never finished")??,
    );
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(read(&out)?, "payloadtool-ran after-gc\n");
    Ok(())
}

/// A `--force` rebuild of a dep revision the running tool came from finishes
/// while the tool runs, and the tool still reads the bytes it started with. Its
/// closure's read lock only means "do not delete".
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn force_rebuild_leaves_running_tool_its_deps() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let gate = tempfile::tempdir()?;
    let counter = gate.path().join("builds");
    // Each build of `data` writes how many there have been.
    ws.write_build_file(
        "tools",
        &format!(
            r#"
target(name = "data", driver = "bash", out = "data.txt",
       run = "echo x >> {c}; n=0; while read -r l; do n=$((n+1)); done < {c}; printf %s $n > $OUT")
"#,
            c = counter.display()
        ),
    );
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "ep", driver = "bash", entrypoint = True, deps = {{"d": "//tools:data"}},
       run = "g={gate}; first=$(cat \"$SRC_D\"); touch \"$g/started\"; i=0; while [ ! -e \"$g/go\" ]; do i=$((i+1)); [ $i -gt 2400 ] && exit 7; sleep 0.05; done; printf '%s %s' \"$first\" \"$(cat \"$SRC_D\")\" > \"$HEPH_TEST_OUT\"")
"#,
            gate = gate.path().display()
        ),
    );
    let out = ws.dir.path().join("out.txt");
    let req = request("//app:ep", ws.dir.path(), &[], &out)?;
    let engine = Arc::clone(&ws.engine);
    let run = tokio::spawn(async move { invoke(&engine, req).await });
    wait_for("the tool to start", || gate.path().join("started").exists()).await?;

    let engine = Arc::clone(&ws.engine);
    let rebuild = tokio::spawn(async move {
        engine
            .clone()
            .result_addr(
                engine.new_state(),
                &parse_addr("//tools:data").expect("addr"),
                OutputMatcher::All,
                &ResultOptions {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .map(drop)
    });
    tokio::time::timeout(Duration::from_secs(60), rebuild)
        .await
        .context("the rebuild waited for the running tool")???;
    assert!(!run.is_finished(), "the tool runs until it is told to go");
    assert_eq!(
        read(&counter)?.lines().count(),
        2,
        "the forced run built the dep again"
    );
    std::fs::write(gate.path().join("go"), b"")?;
    let exit = exited(
        tokio::time::timeout(Duration::from_secs(120), run)
            .await
            .context("the tool never finished")??,
    );
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(
        read(&out)?,
        "1 1",
        "the tool keeps the build it started with"
    );
    Ok(())
}

/// `transitive` is for a target's consumers and an entrypoint has none, so one
/// that declares it is refused with its def instead of ignored. One that sets
/// it to nothing has not declared it.
#[tokio::test]
async fn transitive_on_an_entrypoint_is_refused() -> anyhow::Result<()> {
    for (transitive, refused) in [
        (r#"{"deps": [":dep"]}"#, true),
        (r#"{"tools": [":dep"]}"#, true),
        (r#"{"env": {"A": "1"}}"#, true),
        (r#"{"runtime_pass_env": ["A"]}"#, true),
        ("{}", false),
        (r#"{"deps": []}"#, false),
        ("None", false),
    ] {
        let ws = Workspace::new();
        ws.write_build_file(
            "app",
            &format!(
                r#"
target(name = "dep", driver = "bash", run = "printf d > $OUT", out = "d")
target(name = "ep", driver = "bash", entrypoint = True, transitive = {transitive},
       run = 'echo ran > "$HEPH_TEST_OUT"')
"#
            ),
        );
        let out = ws.dir.path().join("out.txt");
        let outcome = invoke(&ws.engine, request("//app:ep", ws.dir.path(), &[], &out)?).await;
        if !refused {
            assert_eq!(exited(outcome), Exit::Code(0), "transitive = {transitive}");
            continue;
        }
        let Err(err) = outcome else {
            panic!("transitive = {transitive}: not refused with the def: {outcome:?}");
        };
        let err = format!("{err:#}");
        assert!(
            err.contains("`transitive` is not accepted on //app:ep, an entrypoint"),
            "transitive = {transitive}: {err}"
        );
        assert!(!out.exists(), "transitive = {transitive}: the program ran");
    }
    Ok(())
}

/// The process exits as soon as the tool does, so `invoke` drains the cache
/// writes its dep builds queued before the tool starts. With the writer held, it
/// does not finish. Once the writer is released, it does, and a second engine
/// finds the dep cached.
///
/// The dep is a `hash_deps` one because that is built but never materialized,
/// so nothing but the drain waits for its write.
#[tokio::test]
async fn fast_exit_flushes_pending_cache_writes() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let counter = ws.dir.path().join("built.txt");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "dep", driver = "bash", run = "echo x >> {} && printf d > $OUT", out = "d")
target(name = "ep", driver = "exec", entrypoint = True, hash_deps = [":dep"], run = ["true"])
"#,
            counter.display()
        ),
    );
    let out = ws.dir.path().join("out.txt");
    let hold = ws.engine.hold_local_cache_writes();
    let engine = Arc::clone(&ws.engine);
    let req = request("//app:ep", ws.dir.path(), &[], &out)?;
    let mut pending = tokio::spawn(async move { invoke(&engine, req).await });
    assert!(
        tokio::time::timeout(Duration::from_secs(3), &mut pending)
            .await
            .is_err(),
        "invoke must not run the tool while the dep's writes are queued"
    );
    drop(hold);
    let exit = exited(
        tokio::time::timeout(Duration::from_secs(60), pending)
            .await
            .context("invoke never finished once writes were released")??,
    );
    assert_eq!(exit, Exit::Code(0));

    // A second engine on the same home: the dep is a hit.
    let e = ws.reopen()?;
    let exit = exited(invoke(&e, request("//app:ep", ws.dir.path(), &[], &out)?).await);
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(read(&counter)?, "x\n", "the dep was cached");
    Ok(())
}

/// `${read://…}` in the entrypoint's own options is the producer's content. The
/// producer is built first.
#[tokio::test]
async fn entrypoint_resolves_deferred_config() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "infra",
        r#"target(name = "version", driver = "bash", run = "printf 1.4.2 > $OUT", out = "v.txt")"#,
    );
    ws.write_build_file(
        "app",
        r#"target(name = "ep", driver = "exec", entrypoint = True,
       env = {"VERSION": "${read://infra:version}"},
       run = ["/bin/sh", "-c", "printf %s \"$VERSION\" > \"$HEPH_TEST_OUT\""])"#,
    );
    let out = ws.dir.path().join("out.txt");
    let exit = exited(invoke(&ws.engine, request("//app:ep", ws.dir.path(), &[], &out)?).await);
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(read(&out)?, "1.4.2");
    Ok(())
}

/// `--shell` keeps the args rule: undeclared trailing args are refused before
/// anything builds. The shell itself needs a tty, so `entrypoint_shell_pty` in
/// `crates/bin-e2e` tests it.
#[tokio::test]
async fn entrypoint_shell_refuses_undeclared_args() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"
target(name = "boom", driver = "bash", run = "exit 1", out = "x")
target(name = "noargs", driver = "exec", entrypoint = True, deps = {"b": ":boom"}, run = ["/bin/echo"])
"#,
    );
    let out = ws.dir.path().join("out.txt");
    let req = request("//app:noargs", ws.dir.path(), &["x"], &out)?.with_shell(true);
    let err = failed(invoke(&ws.engine, req).await);
    assert!(
        err.downcast_ref::<heph::engine::invoke::UndeclaredArgs>()
            .is_some(),
        "refused before the failing dep built: {err:#}"
    );
    Ok(())
}

/// At the handover the CLI stops reading Ctrl-C as "cancel". It fires exactly
/// once, after everything heph does first and before the tool runs: the managed
/// layer fires it for exec once the closure is materialized. A run that fails
/// before the tool (a refused arg, a failing dep) never hands over, so Ctrl-C
/// keeps cancelling it.
#[tokio::test]
async fn entrypoint_handover_fires_once_before_the_tool() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"
target(name = "dep", driver = "bash", run = "printf d > $OUT", out = "d")
target(name = "boom", driver = "bash", run = "exit 1", out = "x")
target(name = "check", driver = "exec", entrypoint = True, deps = {"d": ":dep"},
       run = ["/bin/sh", "-c", "test -f \"$HEPH_TEST_OUT\""])
target(name = "broken", driver = "exec", entrypoint = True, deps = {"b": ":boom"},
       run = ["/bin/true"])
"#,
    );
    let cwd = ws.dir.path().to_path_buf();
    let marker = ws.dir.path().join("handed-over");
    let handovers = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&handovers);
    let marked = marker.clone();
    // The tool exits 0 only if the handover already ran when it started.
    let req = request("//app:check", &cwd, &[], &marker)?.with_handover(
        hplugin::driver::Handover::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            drop(std::fs::write(&marked, b""));
        }),
    );
    assert_eq!(exited(invoke(&ws.engine, req).await), Exit::Code(0));
    assert_eq!(handovers.load(Ordering::SeqCst), 1);

    for (addr, args) in [("//app:check", &["x"][..]), ("//app:broken", &[][..])] {
        let never = Arc::new(AtomicUsize::new(0));
        let req = request(addr, &cwd, args, &marker)?.with_handover(handover_counter(&never));
        failed(invoke(&ws.engine, req).await);
        assert_eq!(never.load(Ordering::SeqCst), 0, "{addr} {args:?}");
    }
    Ok(())
}

/// At the exit hook the CLI stops reading a TERM as the user cancelling the
/// tool. It fires once, from the driver that reaped the tool: after the tool
/// ended, and before the driver's run returns to anything heph does next (the
/// wrapper's return, the sandbox teardown). A run that fails before the tool
/// never fires it.
///
/// If the CLI marked the exit only when `invoke` returned, a TERM between the
/// tool's exit and that return would make heph exit 130 instead of 1.
#[tokio::test]
async fn entrypoint_exit_hook_fires_where_the_tool_is_reaped() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"
target(name = "boom", driver = "bash", run = "exit 1", out = "x")
target(name = "ends", driver = "exec", entrypoint = True,
       run = ["/bin/sh", "-c", "printf ended > \"$HEPH_TEST_OUT\"; exit 3"])
target(name = "broken", driver = "exec", entrypoint = True, deps = {"b": ":boom"},
       run = ["/bin/true"])
"#,
    );
    let cwd = ws.dir.path().to_path_buf();
    let out = ws.dir.path().join("out");
    // What the tool had written when the hook fired: the hook runs once the
    // tool has exited.
    let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let hook = {
        let seen = Arc::clone(&seen);
        let out = out.clone();
        hplugin::driver::ToolExited::new(move || {
            let wrote = std::fs::read_to_string(&out).unwrap_or_default();
            seen.lock().unwrap_or_else(|e| e.into_inner()).push(wrote);
        })
    };
    // How many times the hook had fired when the driver's run returned to the
    // wrapper. A late TERM can arrive at any time after that.
    let at_return = Arc::new(AtomicUsize::new(usize::MAX));
    let wrapper: heph::engine::InteractiveWrapper = {
        let seen = Arc::clone(&seen);
        let at_return = Arc::clone(&at_return);
        Arc::new(move |inner: heph::engine::InteractiveInner| {
            let seen = Arc::clone(&seen);
            let at_return = Arc::clone(&at_return);
            Box::pin(async move {
                let ran = inner(None, None, None, None).await;
                let fired = seen.lock().unwrap_or_else(|e| e.into_inner()).len();
                at_return.store(fired, Ordering::SeqCst);
                ran.map(|_| heph::engine::TerminalUse::default())
            })
        })
    };
    let req = request("//app:ends", &cwd, &[], &out)?
        .with_on_exit(hook)
        .with_wrapper(wrapper);
    assert_eq!(exited(invoke(&ws.engine, req).await), Exit::Code(3));
    assert_eq!(
        *seen.lock().unwrap_or_else(|e| e.into_inner()),
        ["ended"],
        "fired once, after the tool ended"
    );
    assert_eq!(
        at_return.load(Ordering::SeqCst),
        1,
        "fired before the driver's run returned"
    );

    let never: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
    let hook = {
        let never = Arc::clone(&never);
        hplugin::driver::ToolExited::new(move || {
            never
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(String::new());
        })
    };
    let req = request("//app:broken", &cwd, &[], &out)?.with_on_exit(hook);
    failed(invoke(&ws.engine, req).await);
    assert!(
        never.lock().unwrap_or_else(|e| e.into_inner()).is_empty(),
        "no tool, no exit"
    );
    Ok(())
}

/// A third-party driver as a cdylib would ship it: its own parse declares the
/// entrypoint (no exec underneath), and its run spawns the tool with the SDK's
/// `foreground` spawn, honouring every `RunOptions` field it is sent. The tool
/// is `/bin/sh -c SCRIPT sh <args>`. It writes what it saw to `$HEPH_TEST_OUT`,
/// then exits 42. With `HEPH_TEST_MODE=wait` it traps TERM instead (marker,
/// exit 7) and waits for one.
struct ForegroundTool;

const FOREGROUND_TOOL_SCRIPT: &str = r#"
if [ -n "$HEPH_TEST_LIMITS" ]; then
  { ulimit -n; kill -USR1 $$; echo survived; } > "$HEPH_TEST_LIMITS"
  exit 0
fi
{
  echo "cwd=$(pwd -P)"
  echo "caller=$HEPH_TEST_CALLER"
  echo "root=$HEPH_ROOT"
  for a in "$@"; do echo "arg=[$a]"; done
} > "$HEPH_TEST_OUT"
if [ "$HEPH_TEST_MODE" = wait ]; then
  trap 'echo got-term > "$HEPH_TEST_OUT.term"; exit 7' TERM
  : > "$HEPH_TEST_OUT.ready"
  while :; do sleep 0.05; done
fi
exit 42
"#;

#[async_trait::async_trait]
impl heph::engine::driver_managed::ManagedDriver for ForegroundTool {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: "fgtool".to_string(),
        })
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        hplugin::driver::DriverSchema::default()
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        Ok(hplugin::driver::ParseResponse {
            target_def: hplugin::driver::targetdef::TargetDef {
                addr: req.target_spec.addr.clone(),
                entrypoint: Some(hplugin::driver::targetdef::Entrypoint::new(
                    true,
                    hplugin::driver::targetdef::Workdir::Caller,
                )),
                hash: b"fgtool".to_vec(),
                ..Default::default()
            },
        })
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        _ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        Ok(hplugin::driver::ApplyTransitiveResponse {
            target_def: req.target_def,
        })
    }
    async fn run<'a, 'io>(
        &self,
        req: heph::engine::driver_managed::ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<heph::engine::driver_managed::ManagedRunResponse> {
        use hplugin_sdk::foreground::{PathPolicy, RunnerRef, spawn_foreground};
        let options = req.request.options;
        let hplugin::driver::RunStdio::Inherit(fg) = options.stdio else {
            anyhow::bail!("an entrypoint run is in the caller's terminal");
        };
        let mut args: Vec<OsString> = vec!["-c".into(), FOREGROUND_TOOL_SCRIPT.into(), "sh".into()];
        args.extend(options.args.unwrap_or_default());
        let cmd = hplugin_sdk::foreground::ForegroundCommand::new(
            "/bin/sh",
            args,
            options.base_env.unwrap_or_default(),
            options.cwd.unwrap_or(req.sandbox_pkg_dir),
        )
        .with_foreground(&fg);
        let (child, _) =
            spawn_foreground(RunnerRef::local(), cmd, &PathPolicy::default(), ctoken).await?;
        let exit = child
            .context("spawn the tool")?
            .wait(fg.signals, ctoken)
            .await
            .context("wait for the tool")?;
        if exit == Exit::Code(0) {
            return Ok(heph::engine::driver_managed::ManagedRunResponse::default());
        }
        Err(hplugin::error::ProcessFailed::new(format!("{exit:?}"), Some(exit)).into())
    }
}

/// Over the plugin interface, in-process: a plugin's driver behind the SDK
/// declares an entrypoint and spawns its tool through `hplugin_sdk::foreground`,
/// and the real `Engine::invoke` drives it. The tool runs in the caller's cwd
/// with the caller's env plus `HEPH_ROOT` and the args byte for byte. Its exit
/// code is the outcome. A SIGTERM pushed into the request's signal channel is
/// relayed to the plugin and reaches the tool's trap, and the exit code the trap
/// chose comes back.
///
/// `crates/bin-e2e` has a test of the same name (`tests/cdylib_entrypoint.rs`)
/// that goes through a real `dlopen`, against the test-only
/// `crates/plugin-entrypoint-test-cdylib`, which has the same driver. It covers
/// what this one cannot:
/// - the library's entry;
/// - the plugin's own copies of the SDK's statics and of `tracing`/the
///   supervisor sink (here they are the test binary's, shared with the host);
/// - the plugin's runtime being a separate library instance;
/// - a tty (in-process the tool inherits the test runner's fds).
///
/// This one runs in seconds, and also checks that the sandbox is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn cdylib_entrypoint_runs() -> anyhow::Result<()> {
    let ws = WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_plugin("fgtool", |init| behind_the_seam(init, ForegroundTool))
        .build()?;
    ws.write_build_file("app", r#"target(name = "tool", driver = "fgtool")"#);
    // `HEPH_ROOT` is the engine's root as configured, not canonicalized.
    let root = ws.dir.path();
    let caller = tempfile::tempdir()?;
    let cwd = caller.path().canonicalize()?;

    // Ran to completion: what it saw, and its exit code.
    let out = cwd.join("out");
    let exit = exited(
        invoke(
            &ws.engine,
            request("//app:tool", &cwd, &["a b", "c"], &out)?,
        )
        .await,
    );
    assert_eq!(exit, Exit::Code(42), "the tool's exit code is the outcome");
    assert_eq!(
        read(&out)?,
        format!(
            "cwd={}\ncaller=from-caller\nroot={}\narg=[a b]\narg=[c]\n",
            cwd.display(),
            root.display()
        ),
    );
    assert!(
        invoke_sandboxes(&ws.engine, "app", "tool").is_empty(),
        "the sandbox is gone"
    );

    // A signal to heph, relayed: the tool's TERM trap answers with exit 7.
    let out = cwd.join("waits");
    let mut env = caller_env(&out);
    env.push(("HEPH_TEST_MODE".into(), "wait".into()));
    let (tx, rx) = hplugin::driver::signal_channel();
    let req = InvokeRequest::new(parse_addr("//app:tool")?, &cwd, env).with_signals(rx);
    let engine = Arc::clone(&ws.engine);
    let run = tokio::spawn(async move { invoke(&engine, req).await });
    let ready = cwd.join("waits.ready");
    wait_for("the tool to set its trap", || ready.exists()).await?;
    // SIGTERM is 15 on every supported target.
    tx.send(hplugin::driver::Signal::from_raw(15))
        .context("the relay is open while the tool runs")?;
    let outcome = tokio::time::timeout(Duration::from_secs(120), run)
        .await
        .context("the tool exits once TERM reaches it")??;
    assert_eq!(exited(outcome), Exit::Code(7), "the trap's exit code");
    assert_eq!(read(&cwd.join("waits.term"))?, "got-term\n");
    Ok(())
}

/// An open-file limit below heph's own, as a caller's `ulimit -n` would be.
fn lowered_nofile() -> u64 {
    let mut now = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: a valid resource and a pointer to a live `rlimit`.
    let rc = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut now) };
    assert_eq!(rc, 0, "getrlimit");
    now.rlim_cur.min(1024) - 1
}

/// The caller's open-file soft limit and signal mask reach the tool, not heph's
/// raised limit and std's cleared mask. This holds for a builtin driver and for
/// a plugin driver over the plugin interface: both values travel on the run's
/// `Foreground`. The SIGUSR1 the tool sends itself is blocked and stays pending,
/// so the tool survives it and can report that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn entrypoint_restores_callers_nofile_and_mask() -> anyhow::Result<()> {
    let nofile = lowered_nofile();
    let usr1 = hplugin::driver::Signal::from_raw(libc::SIGUSR1);
    let want = format!("{nofile}\nsurvived\n");

    // Builtin: exec's bash.
    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"
target(name = "ep", driver = "bash", entrypoint = True,
       run = "{ ulimit -n; kill -USR1 $$; echo survived; } > \"$HEPH_TEST_OUT\"")
"#,
    );
    let out = ws.dir.path().join("builtin.txt");
    let req = request("//app:ep", ws.dir.path(), &[], &out)?
        .with_nofile(Some(nofile))
        .with_blocked(vec![usr1]);
    assert_eq!(exited(invoke(&ws.engine, req).await), Exit::Code(0));
    assert_eq!(read(&out)?, want, "builtin");

    // Over the plugin interface.
    let ws = WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_plugin("fgtool", |init| behind_the_seam(init, ForegroundTool))
        .build()?;
    ws.write_build_file("app", r#"target(name = "tool", driver = "fgtool")"#);
    let caller = tempfile::tempdir()?;
    let out = caller.path().join("seam.txt");
    let mut env = caller_env(&out);
    env.push(("HEPH_TEST_LIMITS".into(), out.as_os_str().to_owned()));
    let req = InvokeRequest::new(parse_addr("//app:tool")?, caller.path(), env)
        .with_nofile(Some(nofile))
        .with_blocked(vec![usr1]);
    assert_eq!(exited(invoke(&ws.engine, req).await), Exit::Code(0));
    assert_eq!(read(&out)?, want, "across the seam");
    Ok(())
}

/// Ctrl-C after the deps built but before the handover cancels the run. It ends
/// as a heph-side failure: the handover never fired, the tool never ran, and no
/// sandbox is left.
///
/// The cancel comes while `invoke` waits for the deps' queued cache writes,
/// which the test holds. That is the last wait before the sandbox is made and
/// the closure materialized. The dep is a `hash_deps` one, as in
/// `fast_exit_flushes_pending_cache_writes`, so only the drain waits for its
/// write.
#[tokio::test]
async fn cancel_before_the_handover_spawns_nothing() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let ran = ws.dir.path().join("ran");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "dep", driver = "bash", run = "printf d > $OUT", out = "d")
target(name = "ep", driver = "exec", entrypoint = True, hash_deps = [":dep"],
       run = ["/usr/bin/touch", "{}"])
"#,
            ran.display()
        ),
    );
    let out = ws.dir.path().join("out.txt");
    let fired = Arc::new(AtomicUsize::new(0));
    let hold = ws.engine.hold_local_cache_writes();
    let rs = ws.engine.new_state();
    let req =
        request("//app:ep", ws.dir.path(), &[], &out)?.with_handover(handover_counter(&fired));
    let engine = Arc::clone(&ws.engine);
    let run = tokio::spawn({
        let rs = Arc::clone(&rs);
        async move { engine.invoke(rs, req).await }
    });
    // The dep built and its write is queued behind the hold.
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert!(!run.is_finished(), "invoke must wait for the dep's write");
    rs.ctoken().cancel();
    // Released after the cancel, because a dep's own write is not cancellable.
    // Wherever the wait was, the run must not go on to the tool.
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(hold);
    let outcome = tokio::time::timeout(Duration::from_secs(60), run)
        .await
        .context("a cancelled run must end")??;
    let err = failed(outcome);
    assert!(
        format!("{err:#}").contains("cancel"),
        "a cancellation: {err:#}"
    );
    assert_eq!(fired.load(Ordering::SeqCst), 0, "no handover");
    assert!(!ran.exists(), "the tool never ran");
    assert!(invoke_sandboxes(&ws.engine, "app", "ep").is_empty());
    Ok(())
}

/// An invoking future dropped mid-run (its task is aborted, but the process does
/// not exit) still cleans up. The tool is killed, the sandbox is removed in the
/// background, and its `.owner` lock is released with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn abandoned_invocation_is_reclaimed() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"
target(name = "hold", driver = "bash", entrypoint = True,
       run = "echo $$ > \"$HEPH_TEST_OUT\"; exec sleep 60")
"#,
    );
    let pid_file = ws.dir.path().join("pid");
    let engine = Arc::clone(&ws.engine);
    let req = request("//app:hold", ws.dir.path(), &[], &pid_file)?;
    let run = tokio::spawn(async move { invoke(&engine, req).await });
    wait_for("the tool to start", || {
        std::fs::read_to_string(&pid_file).is_ok_and(|s| s.ends_with('\n'))
    })
    .await?;
    let pid: i32 = read(&pid_file)?.trim().parse()?;
    let live = invoke_sandboxes(&ws.engine, "app", "hold");
    assert_eq!(live.len(), 1, "{live:?}");

    run.abort();
    assert!(run.await.is_err_and(|e| e.is_cancelled()));
    let alive = move || {
        // SAFETY: signal 0 only checks that the pid exists.
        unsafe { libc::kill(pid, 0) == 0 }
    };
    wait_for("the tool to be killed", || !alive()).await?;
    wait_for("the sandbox to be reclaimed", || !live[0].exists()).await?;
    // Nothing left for a sweep, and no lock still held on the parent's
    // contents: a fresh invocation runs and cleans up as usual.
    let exit = exited(
        invoke(
            &ws.engine,
            request("//app:hold", ws.dir.path(), &[], &ws.dir.path().join("x"))?.with_signals({
                let (tx, rx) = hplugin::driver::signal_channel();
                tx.send(hplugin::driver::Signal::from_raw(libc::SIGTERM))?;
                rx
            }),
        )
        .await,
    );
    assert_eq!(exit, Exit::Signal(libc::SIGTERM));
    assert!(invoke_sandboxes(&ws.engine, "app", "hold").is_empty());
    Ok(())
}

/// An entrypoint named `__target_<x>` would put its invocations inside the
/// build sandbox of `//<pkg>/__invoke:<x>`, so it is refused before any dep
/// builds.
#[tokio::test]
async fn entrypoint_name_with_build_sandbox_prefix_is_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"target(name = "__target_x", driver = "exec", entrypoint = True, run = ["true"])"#,
    );
    let out = ws.dir.path().join("out");
    let err = failed(
        invoke(
            &ws.engine,
            request("//app:__target_x", ws.dir.path(), &[], &out)?,
        )
        .await,
    );
    assert!(format!("{err:#}").contains("`__target_`"), "{err:#}");
    assert!(invoke_sandboxes(&ws.engine, "app", "__target_x").is_empty());
    Ok(())
}

/// A target waits for a dep that another engine on the same home is building, or
/// that an invocation's tool is holding, and says so. It sends one
/// `ResultLockWaitStart` for the dep once the wait is longer than the notice
/// threshold (five seconds), and one `ResultLockWaitEnd` when it ends. The dep
/// is shared, not rebuilt.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dep_held_by_another_engine_announces_the_wait() -> anyhow::Result<()> {
    use heph::engine::event::BuildEventKind;
    let ws = Workspace::new();
    let started = ws.dir.path().join("started");
    let built = ws.dir.path().join("built.txt");
    ws.write_build_file(
        "app",
        &format!(
            r#"
target(name = "dep", driver = "bash", out = "d",
       run = "echo x >> {built}; printf x > {started}; sleep 7; printf d > $OUT")
target(name = "top", driver = "bash", deps = {{"d": ":dep"}}, out = "t",
       run = "cat $SRC_D > $OUT")
"#,
            built = built.display(),
            started = started.display(),
        ),
    );
    let other = ws.reopen()?;
    let holder = tokio::spawn({
        let other = Arc::clone(&other);
        async move {
            let rs = other.new_state();
            Arc::clone(&other)
                .result(
                    rs,
                    &heph::htmatcher::Matcher::Addr(parse_addr("//app:dep")?),
                    OutputMatcher::All,
                    &ResultOptions::default(),
                )
                .await
                .map(drop)
        }
    });
    wait_for("the other engine to start building the dep", || {
        started.exists()
    })
    .await?;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = ws.engine.new_state_with_events(false, Some(tx));
    let res = tokio::time::timeout(
        Duration::from_secs(120),
        Arc::clone(&ws.engine).result(
            rs.clone(),
            &heph::htmatcher::Matcher::Addr(parse_addr("//app:top")?),
            OutputMatcher::All,
            &ResultOptions::default(),
        ),
    )
    .await
    .context("the waiter never finished")?;
    res?;
    drop(rs);
    tokio::time::timeout(Duration::from_secs(120), holder).await???;

    let mut kinds = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        kinds.push(ev.kind);
    }
    let on_dep = |k: &BuildEventKind| match k {
        BuildEventKind::ResultLockWaitStart { addr, .. } => Some(("start", addr == "//app:dep")),
        BuildEventKind::ResultLockWaitEnd { addr } => Some(("end", addr == "//app:dep")),
        _ => None,
    };
    let waits: Vec<_> = kinds.iter().filter_map(on_dep).collect();
    assert_eq!(
        waits,
        [("start", true), ("end", true)],
        "one announced wait on the dep: {kinds:?}"
    );
    assert_eq!(read(&built)?, "x\n", "the dep was shared, not rebuilt");
    Ok(())
}

fn recording_workspace(no_shell: bool) -> anyhow::Result<htestkit::Workspace> {
    let seen = Arc::new(std::sync::Mutex::new(None));
    let ws = WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_plugin("recording", move |_| {
            Ok(
                PluginParts::default().with_driver(Box::new(RecordingEntrypoint {
                    seen: Arc::clone(&seen),
                    no_shell,
                })),
            )
        })
        .build()?;
    ws.write_build_file("app", r#"target(name = "ep", driver = "recording")"#);
    Ok(ws)
}

/// Records what the handover is told about the driver that will spawn. The host
/// decides its fallback from that; `pty_fallback_warns_when_plugin_offers_none`
/// in `src/commands/run.rs` tests the host's side.
fn offered_recorder(offered: &Arc<std::sync::Mutex<Vec<bool>>>) -> hplugin::driver::Handover {
    let offered = Arc::clone(offered);
    hplugin::driver::Handover::deciding(move |o| {
        offered.lock().expect("offered").push(o);
        Ok(None)
    })
}

/// What a run gets depends on the driver that spawns. With a driver that has no
/// PTY bit, a default run inherits the terminal, and `--shell` is refused before
/// the handover. With a driver that leaves `--shell` to the host's exec
/// fallback, a PTY is offered to `--shell` whatever the driver's bit says,
/// because that fallback takes a slave.
#[tokio::test]
async fn pty_fallback_warns_when_plugin_offers_none() -> anyhow::Result<()> {
    let elsewhere = tempfile::tempdir()?;
    let out = elsewhere.path().join("out");
    let offered = Arc::new(std::sync::Mutex::new(Vec::new()));

    let ws = recording_workspace(false)?;
    let exit = exited(
        invoke(
            &ws.engine,
            request("//app:ep", elsewhere.path(), &[], &out)?
                .with_handover(offered_recorder(&offered)),
        )
        .await,
    );
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(*offered.lock().expect("offered"), [false], "default run");

    offered.lock().expect("offered").clear();
    let refused = invoke(
        &ws.engine,
        request("//app:ep", elsewhere.path(), &[], &out)?
            .with_shell(true)
            .with_handover(offered_recorder(&offered)),
    )
    .await;
    let msg = match refused {
        Ok(InvokeOutcome::Failed(e)) | Err(e) => format!("{e:#}"),
        Ok(other) => panic!("`--shell` with no PTY must be refused, got {other:?}"),
    };
    assert!(msg.contains("does not offer one"), "{msg}");
    assert!(
        offered.lock().expect("offered").is_empty(),
        "never handed over"
    );

    let ws = recording_workspace(true)?;
    let reached = failed(
        invoke(
            &ws.engine,
            request("//app:ep", elsewhere.path(), &[], &out)?
                .with_shell(true)
                .with_handover(offered_recorder(&offered)),
        )
        .await,
    );
    assert!(
        format!("{reached:#}").contains("not a shell test"),
        "reached the spawn: {reached:#}"
    );
    assert_eq!(*offered.lock().expect("offered"), [true], "the host's exec");
    Ok(())
}

/// An entrypoint is held to its `timeout` like a build: the tool is stopped,
/// the invocation fails as timed out (a heph-side failure, which the CLI exits
/// 125 on), and its sandbox is removed as on any other end.
///
/// The script uses `exec` because on the caller's terminal the tool shares
/// heph's process group and only the direct child is killed. A forked `sleep`
/// would outlive the test.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn entrypoint_past_its_timeout_fails_as_timed_out() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"target(name = "slow", driver = "bash", entrypoint = True, run = "exec sleep 30", timeout = 1)"#,
    );
    let out = ws.dir.path().join("out.txt");
    let started = std::time::Instant::now();
    let err = failed(invoke(&ws.engine, request("//app:slow", ws.dir.path(), &[], &out)?).await);
    assert!(
        format!("{err:#}").contains("//app:slow timed out after 1s"),
        "{err:#}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(9),
        "stopped at the timeout: {:?}",
        started.elapsed()
    );
    assert_eq!(
        invoke_sandboxes(&ws.engine, "app", "slow"),
        Vec::<PathBuf>::new()
    );
    Ok(())
}

/// `--shell` is never timed: a session that lasts longer than its target's
/// `timeout = 1` ends as the person ended it. The test owns the session's PTY,
/// as the CLI does at the handover. It types a command that takes longer than
/// the timeout, then `exit 0`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shell_is_not_held_to_the_timeout() -> anyhow::Result<()> {
    use std::io::{Read as _, Write as _};
    use std::os::fd::{FromRawFd as _, OwnedFd};

    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"target(name = "sh", driver = "bash", entrypoint = True, run = "true", timeout = 1)"#,
    );

    let (mut master, slave) = {
        let (mut m, mut s) = (-1, -1);
        // SAFETY: openpty writes two fds we take ownership of just below.
        let rc = unsafe {
            libc::openpty(
                &mut m,
                &mut s,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        anyhow::ensure!(rc == 0, "openpty: {}", std::io::Error::last_os_error());
        // SAFETY: openpty handed us ownership of the master fd.
        let master = unsafe { OwnedFd::from_raw_fd(m) };
        // SAFETY: openpty handed us ownership of the slave fd.
        let slave = unsafe { OwnedFd::from_raw_fd(s) };
        (std::fs::File::from(master), slave)
    };
    // This thread acts as the person at the prompt. It drains the session's
    // output, which would otherwise block on a full PTY, and types the command
    // at the first prompt. It is detached, and ends when the session's last
    // slave fd closes.
    let mut typist = master.try_clone()?;
    std::thread::spawn(move || {
        let mut seen = Vec::new();
        let mut buf = [0u8; 4096];
        let mut typed = false;
        while let Ok(n @ 1..) = master.read(&mut buf) {
            seen.extend_from_slice(buf.get(..n).unwrap_or_default());
            if !typed && seen.ends_with(b"$ ") {
                typed = true;
                if typist.write_all(b"sleep 3; exit 0\n").is_err() {
                    return;
                }
            }
        }
    });

    let (stops, _stopped) = hplugin::driver::stop_channel();
    let (_resume, continues) = hplugin::driver::continue_channel();
    let handover = hplugin::driver::Handover::deciding(move |_offered| {
        Ok(Some(hplugin::driver::PtyHandover {
            slave,
            stops,
            continues,
        }))
    });
    let out = ws.dir.path().join("out.txt");
    let started = std::time::Instant::now();
    let exit = exited(
        tokio::time::timeout(
            Duration::from_secs(60),
            invoke(
                &ws.engine,
                request("//app:sh", ws.dir.path(), &[], &out)?
                    .with_shell(true)
                    .with_handover(handover),
            ),
        )
        .await
        .context("the session never ended")?,
    );
    assert_eq!(exit, Exit::Code(0));
    assert!(
        started.elapsed() >= Duration::from_secs(3),
        "the session outlasted the timeout: {:?}",
        started.elapsed()
    );
    Ok(())
}

/// An entrypoint's tool finds its support files next to itself, as in a build
/// (`tool_env::tool_support_files_are_staged_next_to_the_tool`): `hello`
/// resolves its own path and reads `../lib/data.txt` from there.
#[tokio::test]
async fn entrypoint_tool_support_files_are_staged_next_to_the_tool() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "sdktool",
        r#"
target(
    name = "tool",
    driver = "bash",
    run = [
        "mkdir -p sdk/bin sdk/lib",
        "echo hello > sdk/lib/data.txt",
        "printf '#!/bin/sh\\ncat \"$(dirname \"$(readlink -f \"$0\")\")/../lib/data.txt\"\\n' > sdk/bin/hello",
        "chmod +x sdk/bin/hello",
    ],
    out = {"hello": "sdk/bin/hello"},
    support_files = ["sdk/"],
)
"#,
    );
    ws.write_build_file(
        "app",
        r#"
target(name = "ep", driver = "bash", entrypoint = True, tools = ["//sdktool:tool"],
       run = "exec > \"$HEPH_TEST_OUT\" 2>&1; hello")
"#,
    );
    let out = ws.dir.path().join("out.txt");
    let outcome = invoke(&ws.engine, request("//app:ep", ws.dir.path(), &[], &out)?).await;
    let exit = exited(outcome);
    let got = read(&out)?;
    assert_eq!(exit, Exit::Code(0), "{got}");
    assert_eq!(got.trim(), "hello", "{got}");
    Ok(())
}

/// An entrypoint gets `$TOOL_ROOT` as a build does
/// (`tool_env::tool_root_names_the_tools_support_files`): it passes a data
/// directory its tool ships on the tool's command line.
#[tokio::test]
async fn entrypoint_tool_root_names_the_tools_support_files() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "greetsdk",
        r#"
target(
    name = "sdk",
    driver = "bash",
    run = [
        "mkdir -p sdk/bin sdk/include",
        "echo hello > sdk/include/greeting.txt",
        "printf '#!/bin/sh\\ncat \"$1/greeting.txt\"\\n' > sdk/bin/greet",
        "chmod +x sdk/bin/greet",
    ],
    out = "sdk/bin/greet",
    support_files = "sdk/include/",
)
"#,
    );
    ws.write_build_file(
        "app",
        r#"
target(name = "ep", driver = "bash", entrypoint = True, tools = ["//greetsdk:sdk"],
       run = "exec > \"$HEPH_TEST_OUT\" 2>&1; greet \"$TOOL_ROOT/sdk/include\"")
"#,
    );
    let out = ws.dir.path().join("out.txt");
    let outcome = invoke(&ws.engine, request("//app:ep", ws.dir.path(), &[], &out)?).await;
    let exit = exited(outcome);
    let got = read(&out)?;
    assert_eq!(exit, Exit::Code(0), "{got}");
    assert_eq!(got.trim(), "hello", "{got}");
    Ok(())
}

/// An entrypoint gets `$HEPH_TOOLS_DIR` as a build does
/// (`tool_env::tools_dir_finds_a_launchers_files_however_it_is_listed`): a
/// launcher listed under a named group, where `$TOOL_ROOT` is unset, finds the
/// file shipped beside it.
#[tokio::test]
async fn entrypoint_tools_dir_finds_a_launchers_files() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "greetcli",
        r#"
target(
    name = "cli",
    driver = "bash",
    run = [
        "mkdir -p lib",
        "echo hello > lib/data.txt",
        "printf '#!/bin/sh\\ncat \"$HEPH_TOOLS_DIR/greetcli/lib/data.txt\"\\n' > greet",
        "chmod +x greet",
    ],
    out = "greet",
    support_files = "lib/",
)
"#,
    );
    ws.write_build_file(
        "app",
        r#"
target(name = "ep", driver = "bash", entrypoint = True,
       tools = {"greeter": ["//greetcli:cli"]},
       run = "exec > \"$HEPH_TEST_OUT\" 2>&1; greet")
"#,
    );
    let out = ws.dir.path().join("out.txt");
    let mut env = caller_env(&out);
    env.push(("HEPH_TOOLS_DIR".into(), "/from/caller".into()));
    let req = InvokeRequest::new(parse_addr("//app:ep")?, ws.dir.path(), env);
    let exit = exited(invoke(&ws.engine, req).await);
    let got = read(&out)?;
    assert_eq!(exit, Exit::Code(0), "{got}");
    assert_eq!(got.trim(), "hello", "{got}");
    Ok(())
}

/// heph owns `HEPH_TOOLS_DIR` for a target with tools. When its only tool is an
/// empty `group`, nothing is staged, and the caller's value is removed from the
/// entrypoint's environment. Otherwise it would look as if heph had set it.
#[tokio::test]
async fn entrypoint_unstaged_tools_unset_the_callers_tools_dir() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "app",
        r#"
target(name = "empty", driver = "group")
target(name = "ep", driver = "bash", entrypoint = True,
       tools = ["//app:empty"],
       run = "exec > \"$HEPH_TEST_OUT\" 2>&1; echo \"${HEPH_TOOLS_DIR-unset}\"")
"#,
    );
    let out = ws.dir.path().join("out.txt");
    let mut env = caller_env(&out);
    env.push(("HEPH_TOOLS_DIR".into(), "/from/caller".into()));
    let req = InvokeRequest::new(parse_addr("//app:ep")?, ws.dir.path(), env);
    let exit = exited(invoke(&ws.engine, req).await);
    let got = read(&out)?;
    assert_eq!(exit, Exit::Code(0), "{got}");
    assert_eq!(got.trim(), "unset", "{got}");
    Ok(())
}

/// heph owns `TOOL_<G>_ROOT`. When a tool group has no root (a workspace source
/// file is not under a package of its own), the caller's `TOOL_ROOT` is removed
/// from the entrypoint's environment. Otherwise it would look as if heph had
/// set it.
#[tokio::test]
async fn entrypoint_rootless_tool_group_unsets_the_callers_tool_root() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("src/script.sh", "echo src\n");
    ws.write_build_file(
        "app",
        r#"
target(name = "ep", driver = "bash", entrypoint = True,
       tools = ["//@heph/fs:file@f=src/script.sh"],
       run = "exec > \"$HEPH_TEST_OUT\" 2>&1; echo \"${TOOL_ROOT-unset}\"")
"#,
    );
    let out = ws.dir.path().join("out.txt");
    let mut env = caller_env(&out);
    env.push(("TOOL_ROOT".into(), "/from/caller".into()));
    let req = InvokeRequest::new(parse_addr("//app:ep")?, ws.dir.path(), env);
    let exit = exited(invoke(&ws.engine, req).await);
    let got = read(&out)?;
    assert_eq!(exit, Exit::Code(0), "{got}");
    assert_eq!(got.trim(), "unset", "{got}");
    Ok(())
}

// ---- `heph run --invocation <ID>` ----

use hcore::diagnostic::HintKind;
use heph::engine::sandbox_cleaner::RemovalGate;
use heph::engine::{ForeignEntry, InvocationId, InvocationInUse, invocation_failure_record};

/// `//app:<name>`'s invocation parent: `<home>/sandbox/app/__invoke/<name>`.
fn invoke_parent(engine: &Engine, name: &str) -> PathBuf {
    engine.home.join("sandbox/app/__invoke").join(name)
}

fn named_request(addr: &str, cwd: &Path, out: &Path, id: &str) -> anyhow::Result<InvokeRequest> {
    Ok(request(addr, cwd, &[], out)?
        .with_invocation(InvocationId::new(id)?, Some("session-a".to_owned())))
}

/// The `InvocationInUse` refusal in a heph-side failure.
fn in_use(outcome: anyhow::Result<InvokeOutcome>) -> InvocationInUse {
    let err = failed(outcome);
    match err.downcast::<InvocationInUse>() {
        Ok(e) => e,
        Err(err) => panic!("expected InvocationInUse, got {err:#}"),
    }
}

/// Makes what a SIGKILLed owner of `id-<id>` leaves: the directory, its free
/// lock file, the tool's files (one read-only directory), and a symlink out
/// of it to `outside`, which must survive the reclaim.
fn leftover(parent: &Path, id: &str, lock: &str, outside: &Path) -> anyhow::Result<PathBuf> {
    let dir = parent.join(format!("id-{id}"));
    std::fs::create_dir_all(dir.join("ws/ro"))?;
    std::fs::write(dir.join(lock), b"")?;
    std::fs::write(dir.join("stale"), b"previous run")?;
    std::fs::write(dir.join("ws/ro/f"), b"x")?;
    std::fs::set_permissions(
        dir.join("ws/ro"),
        std::os::unix::fs::PermissionsExt::from_mode(0o555),
    )?;
    std::os::unix::fs::symlink(outside, dir.join("ws/link"))?;
    Ok(dir)
}

const NAMED_BUILD: &str = r#"
target(name = "ep", driver = "bash", entrypoint = True, params = {"test": heph.core.param()},
       run = "printf '%s' \"$WORKSPACE_ROOT\" > \"$HEPH_TEST_OUT\"; [ ! -e \"$WORKSPACE_ROOT/../stale\" ] || exit 9")
target(name = "hold", driver = "bash", entrypoint = True,
       run = "touch \"$HEPH_TEST_OUT.started\"; i=0; while [ ! -e \"$HEPH_TEST_OUT.go\" ]; do i=$((i+1)); [ $i -gt 2400 ] && exit 7; sleep 0.05; done")
target(name = "parked", driver = "bash", entrypoint = True,
       run = "touch \"$HEPH_TEST_OUT.started\" && exec sleep 60")
target(name = "quick", driver = "bash", entrypoint = True, run = "true")
"#;

/// `--invocation x` runs in `id-x` under the args-hashed invocation parent,
/// and leaves nothing behind: no tree, no ID lock.
#[tokio::test]
async fn invocation_id_places_sandbox() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("app", NAMED_BUILD);
    let out = ws.dir.path().join("out");
    let addr = "//app:ep@test=a";
    let exit = exited(invoke(&ws.engine, named_request(addr, ws.dir.path(), &out, "x")?).await);
    assert_eq!(exit, Exit::Code(0));
    let parent = invoke_parent(&ws.engine, &format!("ep_{}", parse_addr(addr)?.hash_str()));
    let root = PathBuf::from(read(&out)?);
    assert!(
        root.starts_with(parent.join("id-x")),
        "{} is not under {}",
        root.display(),
        parent.join("id-x").display()
    );
    let left: Vec<_> = std::fs::read_dir(&parent)?
        .flatten()
        .map(|e| e.path())
        .collect();
    assert!(
        left.is_empty(),
        "nothing left, the ID lock included: {left:?}"
    );
    Ok(())
}

/// A second live run with the same ID is refused with `InvocationInUse`,
/// naming the holder (its pid and session) and the fix. Once the first has
/// exited, the ID is free again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invocation_id_in_use() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("app", NAMED_BUILD);
    let out = ws.dir.path().join("hold");
    let engine = Arc::clone(&ws.engine);
    let req = named_request("//app:hold", ws.dir.path(), &out, "x")?;
    let first = tokio::spawn(async move { invoke(&engine, req).await });
    let started = ws.dir.path().join("hold.started");
    wait_for("the first run's tool", || started.exists()).await?;

    // From another engine on the same home too: the lock is on disk.
    let other = ws.reopen()?;
    for engine in [&ws.engine, &other] {
        let req = named_request("//app:hold", ws.dir.path(), &out, "x")?;
        let rs = engine.new_state();
        let err = failed(Arc::clone(engine).invoke(Arc::clone(&rs), req).await);
        // A `--json` client reads the remedy by its kind, not the message.
        let record = invocation_failure_record(&rs, &parse_addr("//app:hold")?, &err);
        let fresh: Vec<_> = record
            .diagnostic
            .hints
            .iter()
            .filter(|h| h.kind == HintKind::FreshInvocationId)
            .collect();
        assert_eq!(fresh.len(), 1, "{:?}", record.diagnostic.hints);
        assert_eq!(record.addr.as_deref(), Some("//app:hold"));
        let refused = in_use(Ok(InvokeOutcome::Failed(err)));
        assert_eq!(refused.invocation.as_str(), "x");
        assert_eq!(refused.addr.format(), "//app:hold");
        assert_eq!(refused.holder_pid, Some(std::process::id()));
        assert_eq!(refused.holder_session.as_deref(), Some("session-a"));
        let text = refused.to_string();
        assert!(text.contains("pick a fresh ID"), "{text}");
        assert!(
            text.contains(&format!("or stop pid {}", std::process::id())),
            "{text}"
        );
        assert!(text.contains("see `heph session show session-a`"), "{text}");
    }
    // The same ID on another target is a different invocation.
    let req = named_request("//app:quick", ws.dir.path(), &out, "x")?;
    assert_eq!(exited(invoke(&ws.engine, req).await), Exit::Code(0));

    std::fs::write(ws.dir.path().join("hold.go"), b"")?;
    assert_eq!(exited(first.await?), Exit::Code(0));
    let req = named_request("//app:hold", ws.dir.path(), &out, "x")?;
    assert_eq!(
        exited(invoke(&ws.engine, req).await),
        Exit::Code(0),
        "free once the holder exited"
    );
    Ok(())
}

/// A dropped run's queued teardown holds the ID until its tree is gone. A rerun
/// while the teardown is held at its gate is refused, and one after it ends
/// runs. The gate, not the size of the tree, decides how long the teardown
/// takes, so the refusal does not race it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invocation_id_after_cancel() -> anyhow::Result<()> {
    // Shared with the engine's setup, which cannot borrow it. The gate opens
    // when the last handle drops, so a failing assertion parks no thread.
    let gate = Arc::new(RemovalGate::closed());
    let ws = WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .with_engine({
            let gate = Arc::clone(&gate);
            move |e| e.set_invocation_teardown_gate(&gate)
        })
        .build()?;
    ws.write_build_file("app", NAMED_BUILD);
    let out = ws.dir.path().join("parked");
    let engine = Arc::clone(&ws.engine);
    let req = named_request("//app:parked", ws.dir.path(), &out, "x")?;
    let run = tokio::spawn(async move { invoke(&engine, req).await });
    let started = ws.dir.path().join("parked.started");
    wait_for("the tool to start", || started.exists()).await?;
    run.abort();
    assert!(run.await.is_err_and(|e| e.is_cancelled()));

    // The queued teardown waits at the gate, under the ID's lock. However long
    // it waits, the tree is still there and a rerun is refused.
    let parent = invoke_parent(&ws.engine, "parked");
    in_use(
        invoke(
            &ws.engine,
            named_request("//app:parked", ws.dir.path(), &out, "x")?,
        )
        .await,
    );
    assert!(
        parent.join("id-x").is_dir(),
        "the held teardown has not started"
    );
    gate.open();
    wait_for("the queued teardown to finish", || {
        std::fs::read_dir(&parent).is_ok_and(|rd| rd.count() == 0)
    })
    .await?;
    // The ID is free, so a run takes it (stopped by its signal, as above).
    let req = named_request("//app:parked", ws.dir.path(), &out, "x")?.with_signals({
        let (tx, rx) = hplugin::driver::signal_channel();
        tx.send(hplugin::driver::Signal::from_raw(libc::SIGTERM))?;
        rx
    });
    assert_eq!(
        exited(invoke(&ws.engine, req).await),
        Exit::Signal(libc::SIGTERM)
    );
    Ok(())
}

/// An `id-x` that a dead owner left (`.owner`), and one with only
/// `.owner-pending`, are each removed under the ID's lock without following
/// a symlink out of them. The ID then runs in an empty tree.
#[tokio::test]
async fn invocation_leftover_reclaimed() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("app", NAMED_BUILD);
    let addr = "//app:ep@test=a";
    let parent = invoke_parent(&ws.engine, &format!("ep_{}", parse_addr(addr)?.hash_str()));
    let outside = ws.dir.path().join("outside");
    std::fs::create_dir_all(&outside)?;
    std::fs::write(outside.join("keep"), b"not heph's")?;
    for (id, lock) in [("x", ".owner"), ("y", ".owner-pending")] {
        leftover(&parent, id, lock, &outside)?;
        let out = ws.dir.path().join(format!("out-{id}"));
        // The tool exits 9 if the leftover's `stale` is in its sandbox.
        let req = named_request(addr, ws.dir.path(), &out, id)?;
        assert_eq!(exited(invoke(&ws.engine, req).await), Exit::Code(0), "{id}");
        let here = parent.join(format!("id-{id}"));
        assert!(PathBuf::from(read(&out)?).starts_with(&here), "{id}");
        assert_eq!(
            read(&outside.join("keep"))?,
            "not heph's",
            "{id}: never followed"
        );
        let left: Vec<_> = std::fs::read_dir(&parent)?
            .flatten()
            .map(|e| e.path())
            .collect();
        assert!(left.is_empty(), "{id}: {left:?}");
    }
    Ok(())
}

/// An `id-x` that heph did not make is refused, and is not followed, entered or
/// removed. The cases are a symlink (to a tree that even has an `.owner`), a
/// file, and a directory with no lock file.
#[tokio::test]
async fn invocation_foreign_entry_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("app", NAMED_BUILD);
    let parent = invoke_parent(&ws.engine, "quick");
    std::fs::create_dir_all(&parent)?;
    let victim = ws.dir.path().join("victim");
    std::fs::create_dir_all(&victim)?;
    std::fs::write(victim.join(".owner"), b"")?;
    std::fs::write(victim.join("data"), b"mine")?;
    std::os::unix::fs::symlink(&victim, parent.join("id-link"))?;
    std::fs::write(parent.join("id-file"), b"a file")?;
    std::fs::create_dir_all(parent.join("id-bare"))?;
    std::fs::write(parent.join("id-bare/data"), b"mine")?;
    let out = ws.dir.path().join("out");
    for id in ["link", "file", "bare"] {
        let req = named_request("//app:quick", ws.dir.path(), &out, id)?;
        let err = failed(invoke(&ws.engine, req).await);
        let foreign = err
            .downcast_ref::<ForeignEntry>()
            .unwrap_or_else(|| panic!("{id}: expected ForeignEntry, got {err:#}"));
        assert_eq!(foreign.path, parent.join(format!("id-{id}")));
    }
    // The ID's lock file itself: a symlink (never followed), a directory, a
    // FIFO (whose open must not block). Each is refused at once, with a typed
    // error.
    std::os::unix::fs::symlink(victim.join("data"), parent.join(".id-lnk.lock"))?;
    std::fs::create_dir_all(parent.join(".id-dir.lock"))?;
    let fifo = std::ffi::CString::new(std::os::unix::ffi::OsStringExt::into_vec(
        parent.join(".id-fifo.lock").into_os_string(),
    ))?;
    // SAFETY: `fifo` is a valid NUL-terminated path for the call.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0, "mkfifo");
    for id in ["lnk", "dir", "fifo"] {
        let req = named_request("//app:quick", ws.dir.path(), &out, id)?;
        let err = tokio::time::timeout(Duration::from_secs(30), invoke(&ws.engine, req))
            .await
            .with_context(|| format!("{id}: refused without blocking"))?;
        let err = failed(err);
        let foreign = err
            .downcast_ref::<ForeignEntry>()
            .unwrap_or_else(|| panic!("{id}: expected ForeignEntry, got {err:#}"));
        assert_eq!(foreign.path, parent.join(format!(".id-{id}.lock")));
    }
    assert_eq!(read(&victim.join("data"))?, "mine", "never written through");
    assert!(std::fs::symlink_metadata(parent.join("id-link"))?.is_symlink());
    assert_eq!(read(&victim.join("data"))?, "mine");
    assert!(victim.join(".owner").exists());
    assert_eq!(read(&parent.join("id-file"))?, "a file");
    assert_eq!(read(&parent.join("id-bare/data"))?, "mine");
    let names: std::collections::BTreeSet<_> = std::fs::read_dir(&parent)?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        [
            ".id-dir.lock",
            ".id-fifo.lock",
            ".id-lnk.lock",
            "id-bare",
            "id-file",
            "id-link"
        ]
        .map(String::from)
        .into(),
        "nothing created or left beside them, the ID locks included"
    );
    Ok(())
}

/// Of two creators on one dead leftover, exactly one runs and the other is
/// refused with `InvocationInUse`. When the sweep of `heph gc` races a creator
/// that reclaims a leftover at the same path, the creator is never refused and
/// never fails.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn invocation_races() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("app", NAMED_BUILD);
    let outside = ws.dir.path().join("outside");
    std::fs::create_dir_all(&outside)?;
    let out = ws.dir.path().join("hold");
    leftover(&invoke_parent(&ws.engine, "hold"), "x", ".owner", &outside)?;
    let engines = [Arc::clone(&ws.engine), ws.reopen()?];
    let mut runs = Vec::new();
    for engine in &engines {
        let engine = Arc::clone(engine);
        let req = named_request("//app:hold", ws.dir.path(), &out, "x")?;
        runs.push(tokio::spawn(async move { invoke(&engine, req).await }));
    }
    // The loser returns while the winner's tool still runs.
    wait_for(
        "one creator to be refused while the other holds the ID",
        || runs.iter().any(|r| r.is_finished()),
    )
    .await?;
    let i = runs
        .iter()
        .position(|r| r.is_finished())
        .context("a finished run")?;
    in_use(runs.remove(i).await?);
    std::fs::write(ws.dir.path().join("hold.go"), b"")?;
    assert_eq!(runs.len(), 1, "one winner");
    for winner in runs {
        assert_eq!(exited(winner.await?), Exit::Code(0));
    }

    // gc's sweep against creators reclaiming a leftover at the same path.
    let parent = invoke_parent(&ws.engine, "quick");
    for round in 0..30 {
        leftover(&parent, "x", ".owner", &outside)?;
        let gc = {
            let engine = Arc::clone(&engines[1]);
            tokio::spawn(async move { Arc::clone(&engine).gc_all(engine.new_state()).await })
        };
        let req = named_request("//app:quick", ws.dir.path(), &out, "x")?;
        assert_eq!(
            exited(invoke(&ws.engine, req).await),
            Exit::Code(0),
            "round {round}"
        );
        gc.await??;
    }
    Ok(())
}

/// A workspace whose engine maps build sandboxes through fake FUSE roots
/// `lower` and `upper` (nothing mounted, nothing redirected).
fn fake_fuse_workspace(lower: &Path, upper: &Path) -> anyhow::Result<htestkit::Workspace> {
    let (lower, upper) = (lower.to_path_buf(), upper.to_path_buf());
    WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .with_engine(move |e| e.set_fake_fuse_dirs(lower.clone(), upper.clone()))
        .build()
}

/// An invocation never goes through FUSE, on any platform. With the engine
/// mapping build sandboxes through (fake) FUSE roots, `--prepare`'s
/// `sandbox_ws` and the run's `InvocationStart` sandbox are still the plain
/// paths under `<home>/sandbox`, where the tool actually runs.
#[tokio::test]
async fn invocation_paths_never_go_through_fuse() -> anyhow::Result<()> {
    let fake = tempfile::tempdir()?;
    let (lower, upper) = (fake.path().join("lower"), fake.path().join("upper"));
    let ws = fake_fuse_workspace(&lower, &upper)?;
    ws.write_build_file("app", NAMED_BUILD);
    let plain = invoke_parent(&ws.engine, "quick").join("id-x");

    let prepared = Arc::clone(&ws.engine)
        .prepare_invocation(
            ws.engine.new_state(),
            heph::engine::PrepareRequest::new(
                parse_addr("//app:quick")?,
                Vec::new(),
                Default::default(),
                InvocationId::new("x")?,
            ),
        )
        .await?;
    assert_eq!(prepared.sandbox_ws, plain.join("ws"));
    assert!(!prepared.sandbox_ws.starts_with(fake.path()));

    let started: Arc<std::sync::Mutex<Vec<PathBuf>>> = Arc::default();
    let out = ws.dir.path().join("out");
    let req = named_request("//app:quick", ws.dir.path(), &out, "x")?.with_on_start(
        heph::engine::InvocationStartHook::new({
            let started = Arc::clone(&started);
            move |s| {
                started
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(s.sandbox.clone())
            }
        }),
    );
    assert_eq!(exited(invoke(&ws.engine, req).await), Exit::Code(0));
    let started = started.lock().unwrap_or_else(|e| e.into_inner()).clone();
    assert_eq!(started, [plain], "the start event names the plain path");
    assert!(
        !lower.exists() && !upper.exists(),
        "nothing under FUSE's roots"
    );
    Ok(())
}

/// The `InvocationStart` hook that records each run's sandbox into `into`.
fn record_sandbox(into: &Arc<std::sync::Mutex<Vec<PathBuf>>>) -> heph::engine::InvocationStartHook {
    let into = Arc::clone(into);
    heph::engine::InvocationStartHook::new(move |s| {
        into.lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(s.sandbox.clone());
    })
}

/// An entrypoint whose `debug` endpoint's `program` is `:bin`'s one output
/// file; the tool writes its `$WORKSPACE_ROOT`, and whether the file at
/// `$HEPH_TEST_PROG` exists while it runs.
const PROGRAM_BUILD: &str = r#"
target(name = "bin", driver = "bash", run = "echo bin > $OUT", out = "bin")
target(name = "ep", driver = "bash", entrypoint = True, deps = [":bin"],
    run = 'echo ${endpoint:debug} > /dev/null; printf "%s" "$WORKSPACE_ROOT" > "$HEPH_TEST_OUT"; if [ -f "$HEPH_TEST_PROG" ]; then echo yes; else echo no; fi > "$HEPH_TEST_OUT.prog"',
    endpoints = {"debug": heph.core.endpoint(protocol = "gdb-remote", port = 2345, program = "//app:bin")})
"#;

/// An invocation never goes through FUSE, so what `--prepare` prints is where
/// the run is. With the engine mapping build sandboxes through (fake) FUSE
/// roots, its `sandbox_ws` is the workspace the run with the same ID actually
/// runs in. Its `program` is a file there while the tool runs, and nothing is
/// made under FUSE's roots.
#[tokio::test]
async fn prepare_paths_under_fuse() -> anyhow::Result<()> {
    let fake = tempfile::tempdir()?;
    let (lower, upper) = (fake.path().join("lower"), fake.path().join("upper"));
    let ws = fake_fuse_workspace(&lower, &upper)?;
    ws.write_build_file("app", PROGRAM_BUILD);
    let mut binding = hplugin::driver::EndpointBinding::default();
    binding.insert(
        hmodel::endpoint::EndpointName::new("debug")?,
        std::num::NonZeroU16::new(41234).context("port")?,
    );

    let prepared = Arc::clone(&ws.engine)
        .prepare_invocation(
            ws.engine.new_state(),
            heph::engine::PrepareRequest::new(
                parse_addr("//app:ep")?,
                Vec::new(),
                binding.clone(),
                InvocationId::new("x")?,
            ),
        )
        .await?;
    let [debug] = &prepared.endpoints[..] else {
        panic!("one endpoint: {prepared:?}");
    };
    let program = debug.program.clone().context("debug's program")?;
    assert!(
        !program.starts_with(fake.path()) && !prepared.sandbox_ws.starts_with(fake.path()),
        "{prepared:?} goes through FUSE's roots"
    );

    let started: Arc<std::sync::Mutex<Vec<PathBuf>>> = Arc::default();
    let out = ws.dir.path().join("out");
    let mut env = caller_env(&out);
    env.push(("HEPH_TEST_PROG".into(), program.clone().into_os_string()));
    let req = InvokeRequest::new(parse_addr("//app:ep")?, ws.dir.path(), env)
        .with_endpoints(binding)
        .with_invocation(InvocationId::new("x")?, None)
        .with_on_start(record_sandbox(&started));
    assert_eq!(exited(invoke(&ws.engine, req).await), Exit::Code(0));

    let started = started.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let [sandbox] = &started[..] else {
        panic!("one start event: {started:?}");
    };
    assert_eq!(sandbox.join("ws"), prepared.sandbox_ws, "the start event");
    assert_eq!(
        PathBuf::from(read(&out)?),
        prepared.sandbox_ws,
        "the tool's $WORKSPACE_ROOT"
    );
    assert_eq!(
        read(&ws.dir.path().join("out.prog"))?,
        "yes\n",
        "the program was not at {program:?} during the run"
    );
    assert!(
        !lower.exists() && !upper.exists(),
        "nothing under FUSE's roots"
    );
    Ok(())
}

/// Each run writes a stray file into its sandbox's workspace, outside any
/// output, after recording whether one was already there.
const LITTER_BUILD: &str = r#"
target(name = "litter", driver = "bash", entrypoint = True,
    run = 'if [ -e "$WORKSPACE_ROOT/stray" ]; then echo present; else echo absent; fi > "$HEPH_TEST_OUT"; echo stray > "$WORKSPACE_ROOT/stray"')
"#;

/// An ID that runs again starts in an empty tree, also with the engine mapping
/// build sandboxes through (fake) FUSE roots, which an invocation never uses. A
/// stray file that a run of ID x leaves in its workspace is gone when ID x runs
/// again. The tree is removed after each run, and nothing is made under FUSE's
/// roots.
#[tokio::test]
async fn invocation_reuse_under_fuse_starts_empty() -> anyhow::Result<()> {
    let fake = tempfile::tempdir()?;
    let (lower, upper) = (fake.path().join("lower"), fake.path().join("upper"));
    let ws = fake_fuse_workspace(&lower, &upper)?;
    ws.write_build_file("app", LITTER_BUILD);
    let parent = invoke_parent(&ws.engine, "litter");
    for run in ["first", "second"] {
        let out = ws.dir.path().join(run);
        let req = named_request("//app:litter", ws.dir.path(), &out, "x")?;
        assert_eq!(
            exited(invoke(&ws.engine, req).await),
            Exit::Code(0),
            "{run}"
        );
        assert_eq!(
            read(&out)?,
            "absent\n",
            "{run}: the workspace started with a stray file"
        );
        let left: Vec<_> = std::fs::read_dir(&parent)?
            .flatten()
            .map(|e| e.path())
            .collect();
        assert!(left.is_empty(), "{run}: left behind {left:?}");
    }
    assert!(
        !lower.exists() && !upper.exists(),
        "nothing under FUSE's roots"
    );
    Ok(())
}

/// A free `.id-<ID>.lock` that a SIGKILLed owner left does not block the ID,
/// whatever its stamp: the ID runs, and the stale file is removed with the run.
#[tokio::test]
async fn invocation_stale_id_lock_acquirable() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("app", NAMED_BUILD);
    let parent = invoke_parent(&ws.engine, "quick");
    std::fs::create_dir_all(&parent)?;
    let out = ws.dir.path().join("out");
    for (id, stamp) in [
        ("g", &b"\x00not json{"[..]),
        ("s", br#"{"pid":4194304,"session":"gone"}"#),
        ("e", b""),
    ] {
        std::fs::write(parent.join(format!(".id-{id}.lock")), stamp)?;
        let req = named_request("//app:quick", ws.dir.path(), &out, id)?;
        assert_eq!(exited(invoke(&ws.engine, req).await), Exit::Code(0), "{id}");
        assert!(
            !parent.join(format!(".id-{id}.lock")).exists(),
            "{id}: released like any other"
        );
    }
    Ok(())
}

/// An upper-case ID is refused before anything touches the disk, by the
/// same check on every platform: on a case-insensitive volume `id-Vsc` and
/// `id-vsc` would be one directory.
#[test]
fn invocation_id_case() {
    let err = InvocationId::new("Vsc").expect_err("upper case refused");
    assert_eq!(err.given, "Vsc");
    assert!(err.to_string().contains("lowercase"), "{err}");
    let ok = InvocationId::new("vsc").expect("lowercase accepted");
    assert_eq!(ok.as_str(), "vsc");
}
