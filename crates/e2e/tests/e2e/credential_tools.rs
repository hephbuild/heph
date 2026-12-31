//! An `exec` credential source whose command comes from `tools`.
//!
//! The CLI is a target. The credential's first fetch builds it, on the edge
//! credential → tool, and stages it into a sandbox that the engine keeps for
//! the engine's life. The command runs from there with the tools first on
//! PATH. The CLI's name is on no host PATH, so a fetch that succeeds ran the
//! built tool.
#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{self, Workspace};
use anyhow::Context as _;
use heph::engine::credential::{CannotRefresh, RefreshCannot};
use heph::engine::{OutputMatcher, ResultOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The CLI's name: on no host's PATH.
const CLI: &str = "heph-e2e-cred-tool-cli";

/// The time limit of every run here. Without it, a fetch that waits on a lock
/// it holds hangs the test.
const BOUND: Duration = Duration::from_secs(120);

/// Lines in `path`; 0 when it does not exist.
fn lines(path: &Path) -> usize {
    std::fs::read_to_string(path).map_or(0, |s| s.lines().count())
}

/// The counters a fixture's tool and CLI append to.
struct Counters {
    /// One line per build of `//tools:cli`.
    built: PathBuf,
    /// One line per run of the CLI.
    ran: PathBuf,
}

/// `//tools:cli`, a bash target whose output is [`CLI`], a script that
/// prints `{"t":"tool:<where it ran from>"}`. Its builds and runs are counted.
/// `slow` makes the build sleep after marking itself started.
fn write_tool(ws: &Workspace, slow: bool) -> Counters {
    let built = ws.dir.path().join("tool-built");
    let ran = ws.dir.path().join("cli-ran");
    ws.write_file(
        "tools/cli.sh",
        &format!(
            "#!/bin/sh\necho x >> '{ran}'\nprintf '{{\"t\":\"tool:%s\"}}' \"$(command -v {CLI})\"\n",
            ran = ran.display()
        ),
    );
    let sleep = if slow { "sleep 3; " } else { "" };
    ws.write_build_file(
        "tools",
        &format!(
            r#"target(name = "cli", driver = "bash", out = "{CLI}",
       deps = {{"s": "//@heph/fs:file@f=tools/cli.sh"}},
       run = "echo x >> {built}; {sleep}cp $SRC_S $OUT && chmod +x $OUT")
"#,
            built = built.display()
        ),
    );
    Counters { built, ran }
}

/// `//<name>:<name>`, a bash target whose one output is the file `name`, an
/// executable shell script with `body` after its shebang. `extra` is spliced
/// into the target's arguments.
fn write_script_tool(ws: &Workspace, name: &str, body: &str, extra: &str) {
    ws.write_file(&format!("{name}/{name}.sh"), &format!("#!/bin/sh\n{body}"));
    ws.write_build_file(
        name,
        &format!(
            r#"target(name = "{name}", driver = "bash", out = "{name}", {extra}
       deps = {{"s": "//@heph/fs:file@f={name}/{name}.sh"}},
       run = "cp $SRC_S $OUT && chmod +x $OUT")
"#
        ),
    );
}

/// `//auth:t`, which takes its material from `sources` and presents `T`, and
/// `//app:a`, an uncached consumer that prints it.
fn write_credential(ws: &Workspace, sources: &str, extra: &str) {
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential", {extra}
       sources = [{sources}],
       present = {{"env": {{"T": "${{t}}"}}}})
"#
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
}

fn tool_source() -> String {
    format!(r#"heph.auth.exec(["{CLI}"], fields = {{"t": "t"}}, tools = ["//tools:cli"])"#)
}

/// The usual fixture: the tool, and a credential whose one source runs it.
/// Its material lives ten minutes, so [`refresh`] can make it expire.
fn tool_workspace() -> (Workspace, Counters) {
    let ws = Workspace::new();
    let counters = write_tool(&ws, false);
    write_credential(&ws, &tool_source(), r#"ttl = "10m","#);
    (ws, counters)
}

/// The fetch sandboxes the engines of this process keep under `home`.
fn kept_sandboxes(home: &Path) -> Vec<PathBuf> {
    let root = home
        .join("auth")
        .join("fetch")
        .join(std::process::id().to_string());
    let Ok(rd) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    // The pid directory also holds the engine's `.lock`, which is no sandbox.
    rd.flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}

async fn def_hash(engine: &Arc<heph::engine::Engine>, addr: &str) -> anyhow::Result<Vec<u8>> {
    let addr = heph::htaddr::parse_addr(addr)?;
    let def = Arc::clone(engine)
        .get_def(engine.new_state(), &addr)
        .await?;
    Ok(def.target_def.hash.clone())
}

async fn hashin(engine: &Arc<heph::engine::Engine>, addr: &str) -> anyhow::Result<String> {
    let addr = heph::htaddr::parse_addr(addr)?;
    Ok(Arc::clone(engine)
        .meta(engine.new_state(), &addr)
        .await?
        .hashin)
}

/// Run `addr` on `engine` in a request of its own, under [`BOUND`].
async fn run_on(engine: &Arc<heph::engine::Engine>, addr: &str) -> anyhow::Result<String> {
    let addr = heph::htaddr::parse_addr(addr)?;
    let r = tokio::time::timeout(
        BOUND,
        Arc::clone(engine).result_addr(
            engine.new_state(),
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        ),
    )
    .await
    .context("the run hung")??;
    Ok(common::artifact_string(&r))
}

/// Re-runs `//auth:t`'s first source, as the host side of a helper callback
/// does once the material has expired. The refresh shares the cell that a
/// run's first fetch published to, so a usable entry there or in the store
/// would be its answer. This function first moves `engine`'s wall clock past
/// the fixture's `ttl`. Both entries then expire, and the refresh runs the
/// source.
async fn refresh(engine: &Arc<heph::engine::Engine>) -> anyhow::Result<String> {
    engine.advance_wall_clock(std::time::Duration::from_secs(11 * 60));
    let m = crate::credential_refresh::refresh_held(
        engine,
        "//auth:t",
        crate::credential_refresh::never_acquired(),
    )
    .await?;
    m.fields.get("t").cloned().context("no `t` field")
}

/// When the CLI is not on the host PATH, the source acquires through the
/// built tool. The tool runs from the kept sandbox's `bin/`, which is first
/// on its PATH.
#[tokio::test]
async fn an_exec_source_runs_its_cli_from_a_tool_target() -> anyhow::Result<()> {
    let host_path = std::env::var_os("PATH").unwrap_or_default();
    assert!(
        !std::env::split_paths(&host_path).any(|d| d.join(CLI).exists()),
        "{CLI} must not be on the host PATH"
    );
    let (ws, c) = tool_workspace();
    let got = run_on(&ws.engine, "//app:a").await?;
    let path = got.strip_prefix("tool:").context(got.clone())?;
    let home: &Path = &ws.engine.home;
    let sandboxes = kept_sandboxes(home);
    assert_eq!(sandboxes.len(), 1, "one kept sandbox: {sandboxes:?}");
    assert_eq!(
        Path::new(path),
        sandboxes[0].join("bin").join(CLI),
        "the command found itself first on PATH, in the kept sandbox"
    );
    assert_eq!((lines(&c.built), lines(&c.ran)), (1, 1));
    Ok(())
}

/// A chain walk resolves the tools' defs and builds none of them.
#[tokio::test]
async fn a_tool_probe_builds_nothing() -> anyhow::Result<()> {
    let (ws, c) = tool_workspace();
    let addr = heph::htaddr::parse_addr("//auth:t")?;
    let spec = ws.get_spec("//auth:t").await?;
    let def = heph::plugincredential::parse_declaration(&spec)?;
    let walk = ws
        .engine
        .walk_chain(&ws.engine.new_state(), &addr, &def)
        .await
        .expect("walk");
    assert_eq!(
        walk[0].skipped, None,
        "the tool resolves, so the source applies"
    );
    assert_eq!(lines(&c.built), 0, "the probe built the tool");
    assert!(kept_sandboxes(&ws.engine.home).is_empty());
    Ok(())
}

/// When a tool does not resolve, its source is skipped with a reason that
/// names the tool, and the next source wins.
#[tokio::test]
async fn an_undeclared_tool_skips_the_source_naming_it() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_file("secrets/t.json", r#"{"t":"from-file"}"#);
    let file = ws.dir.path().join("secrets/t.json");
    write_credential(
        &ws,
        &format!(
            r#"heph.auth.exec(["{CLI}"], fields = {{"t": "t"}}, tools = ["//tools:nope"]),
           heph.auth.file("{}", fields = {{"t": "t"}})"#,
            file.display()
        ),
        "",
    );
    let addr = heph::htaddr::parse_addr("//auth:t")?;
    let spec = ws.get_spec("//auth:t").await?;
    let def = heph::plugincredential::parse_declaration(&spec)?;
    let walk = ws
        .engine
        .walk_chain(&ws.engine.new_state(), &addr, &def)
        .await
        .expect("walk");
    let reason = walk[0]
        .skipped
        .as_deref()
        .context("the exec source applied")?;
    assert!(reason.contains("//tools:nope"), "{reason}");
    assert_eq!(walk[1].skipped, None);
    assert_eq!(run_on(&ws.engine, "//app:a").await?, "from-file");
    Ok(())
}

/// An earlier source wins, so the exec source's tool is never built.
#[tokio::test]
async fn only_the_winning_sources_tools_are_built() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let c = write_tool(&ws, false);
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf 'ok' > o.txt"])"#,
    );
    // `HOME` is set wherever the suite runs, so the env source applies
    // and the test does not touch the process environment. It gives `home`,
    // not `t`, so the presentation reads `home`. Every source must yield what
    // the presenter reads, so the exec source maps its `t` to `home` too.
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential",
       sources = [heph.auth.env(["HOME"]),
                  heph.auth.exec(["{CLI}"], fields = {{"home": "t"}}, tools = ["//tools:cli"])],
       present = {{"env": {{"T": "${{home}}"}}}})
"#
        ),
    );
    assert_eq!(run_on(&ws.engine, "//app:a").await?, "ok");
    assert_eq!(lines(&c.built), 0, "the losing source's tool was built");
    assert!(kept_sandboxes(&ws.engine.home).is_empty());
    Ok(())
}

/// The key of stored material comes from the declaration alone. So after the
/// tool's content changes, a new engine takes the stored entry and runs no
/// command.
#[tokio::test]
async fn tools_do_not_move_the_resolution_key() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let c = write_tool(&ws, false);
    write_credential(&ws, &tool_source(), r#"ttl = "1h","#);
    run_on(&ws.engine, "//app:a").await?;
    assert_eq!(lines(&c.ran), 1);
    let script = ws.dir.path().join("tools/cli.sh");
    let mut body = std::fs::read_to_string(&script)?;
    body.push_str("# another revision\n");
    std::fs::write(&script, body)?;
    let engine = ws.reopen()?;
    run_on(&engine, "//app:a").await?;
    assert_eq!(lines(&c.ran), 1, "the tool's content moved the key");
    Ok(())
}

/// A tool's hashin is the same whether a credential uses it or not.
#[tokio::test]
async fn a_credential_tool_is_an_ordinary_target() -> anyhow::Result<()> {
    let (used, _) = tool_workspace();
    run_on(&used.engine, "//app:a").await?;
    let alone = Workspace::new();
    write_tool(&alone, false);
    // The counters' paths are in the run line and differ per workspace, so
    // `alone` takes the tool's BUILD file from `used`.
    std::fs::copy(
        used.dir.path().join("tools/BUILD"),
        alone.dir.path().join("tools/BUILD"),
    )?;
    std::fs::copy(
        used.dir.path().join("tools/cli.sh"),
        alone.dir.path().join("tools/cli.sh"),
    )?;
    let alone_engine = alone.reopen()?;
    assert_eq!(
        hashin(&used.engine, "//tools:cli").await?,
        hashin(&alone_engine, "//tools:cli").await?
    );
    Ok(())
}

/// An exec source without tools has a key that does not mention tools. It
/// runs whatever the host PATH resolves, and keeps no sandbox.
#[tokio::test]
async fn exec_without_tools_keys_and_runs_as_today() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_credential(
        &ws,
        r#"heph.auth.exec(["sh", "-c", "printf '{\"t\":\"host\"}'"], fields = {"t": "t"})"#,
        "",
    );
    let addr = heph::htaddr::parse_addr("//auth:t")?;
    let spec = ws.get_spec("//auth:t").await?;
    let def = heph::plugincredential::parse_declaration(&spec)?;
    let walk = ws
        .engine
        .walk_chain(&ws.engine.new_state(), &addr, &def)
        .await
        .expect("walk");
    assert_eq!(walk[0].label, "exec(sh)", "the label is as it was");
    assert_eq!(run_on(&ws.engine, "//app:a").await?, "host");
    assert!(kept_sandboxes(&ws.engine.home).is_empty());
    // The key is the serialized declaration. An empty `tools` must not appear
    // in it, or entries stored before `tools` existed would not be found.
    let json = serde_json::to_string(&def.sources[0])?;
    assert!(!json.contains("tools"), "{json}");
    Ok(())
}

/// A tool that needs the credential it serves is a cycle. It is refused with
/// an error that names its path, and never hangs.
#[tokio::test]
async fn a_tool_needing_its_own_credential_is_refused_naming_the_cycle() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_tool(&ws, false);
    write_credential(&ws, &tool_source(), "");
    let tools_build = std::fs::read_to_string(ws.dir.path().join("tools/BUILD"))?;
    ws.write_build_file(
        "tools",
        &tools_build.replace(
            "driver = \"bash\",",
            "driver = \"bash\", credentials = [\"//auth:t\"],",
        ),
    );
    let e = match run_on(&ws.engine, "//app:a").await {
        Ok(v) => panic!("the cycle ran: {v}"),
        Err(e) => e,
    };
    // The requested target records the cycle as its own failure. That record
    // is compact: it keeps the culprit typed, but not the cause.
    let failure = hcore::hmemoizer::downcast_chain_ref::<hplugin::error::TargetFailure>(&e)
        .unwrap_or_else(|| panic!("a TargetFailure, got: {e:#}"));
    assert_eq!(failure.addr.format(), "//app:a", "{e:#}");
    // The credential's own fetch fails with the typed cycle, whose path goes
    // through the tool.
    let addr = heph::htaddr::parse_addr("//auth:t")?;
    let chain = heph::engine::credential::Chain::root();
    let e = match tokio::time::timeout(
        BOUND,
        ws.engine
            .acquire_credential(&ws.engine.new_state(), &addr, &chain),
    )
    .await
    .context("the fetch hung")?
    {
        Ok(_) => panic!("the cycle fetched"),
        Err(e) => e,
    };
    let cycle = hcore::hmemoizer::find::<hplugin::error::CycleError>(&e)
        .unwrap_or_else(|| panic!("a CycleError, got: {e:#}"));
    let path: Vec<String> = cycle.path.iter().map(|a| a.format()).collect();
    assert_eq!(path, ["//auth:t", "//tools:cli", "//auth:t"], "{e:#}");
    Ok(())
}

/// Once the run's material has expired, a refresh runs the command in the
/// sandbox the first fetch kept, and resolves no tool. So it still runs when
/// the tool's package is gone. An engine that kept no sandbox refuses the
/// refresh, without resolving anything.
#[tokio::test]
async fn a_refresh_runs_in_the_kept_sandbox_with_no_result_lock() -> anyhow::Result<()> {
    let (ws, c) = tool_workspace();
    run_on(&ws.engine, "//app:a").await?;
    let kept = kept_sandboxes(&ws.engine.home);
    std::fs::remove_file(ws.dir.path().join("tools/BUILD"))?;
    let got = refresh(&ws.engine).await?;
    assert_eq!(
        got,
        format!("tool:{}", kept[0].join("bin").join(CLI).display())
    );
    assert_eq!(lines(&c.ran), 2, "the refresh ran the command");
    assert_eq!(lines(&c.built), 1, "the refresh built nothing");

    let fresh = ws.reopen()?;
    assert_refused_without_sandbox(refresh(&fresh).await)?;
    assert_eq!(lines(&c.ran), 2);
    Ok(())
}

/// Checks that a refresh was refused, with the typed error, because no
/// sandbox was kept.
fn assert_refused_without_sandbox(got: anyhow::Result<String>) -> anyhow::Result<()> {
    let e = match got {
        Ok(v) => anyhow::bail!("refreshed with no kept sandbox: {v}"),
        Err(e) => e,
    };
    let refused = hcore::hmemoizer::find::<RefreshCannot>(&e)
        .with_context(|| format!("a typed RefreshCannot: {e:?}"))?;
    assert_eq!(refused.credential.format(), "//auth:t");
    assert_eq!(refused.why, CannotRefresh::NoKeptSandbox, "{e:#}");
    Ok(())
}

/// A `--force` rebuild of the tool completes while the sandbox holds its
/// staged content. A later refresh, once the run's material has expired,
/// still runs the command in that sandbox.
#[tokio::test]
async fn a_forced_rebuild_of_the_tool_during_a_run_does_not_hang_and_refresh_keeps_working()
-> anyhow::Result<()> {
    let (ws, c) = tool_workspace();
    run_on(&ws.engine, "//app:a").await?;
    let tool = heph::htaddr::parse_addr("//tools:cli")?;
    tokio::time::timeout(
        BOUND,
        Arc::clone(&ws.engine).result_addr(
            ws.engine.new_state(),
            &tool,
            OutputMatcher::All,
            &ResultOptions {
                force: true,
                ..ResultOptions::default()
            },
        ),
    )
    .await
    .context("the forced rebuild hung")??;
    assert_eq!(lines(&c.built), 2, "the forced rebuild ran");
    assert!(refresh(&ws.engine).await?.starts_with("tool:"));
    assert_eq!(lines(&c.ran), 2);
    Ok(())
}

/// Removes every disk store entry under `home`, as if the material had expired
/// on disk. A refresh reads the store first, and an entry that is still usable
/// would be its answer. In a real refresh the engine's cell has expired too:
/// [`refresh`] moves the wall clock for that, and a direct caller forgets the
/// cell.
fn lapse_store(home: &Path) -> anyhow::Result<()> {
    for e in std::fs::read_dir(home.join("auth"))?.flatten() {
        if e.path().extension().is_some_and(|x| x == "json") {
            std::fs::remove_file(e.path())?;
        }
    }
    Ok(())
}

/// Rewrites `//tools:cli` so that its build fails. Its builds are still
/// counted.
fn break_tool(ws: &Workspace, c: &Counters) {
    ws.write_build_file(
        "tools",
        &format!(
            r#"target(name = "cli", driver = "bash", out = "{CLI}",
       run = "echo x >> {built}; exit 1")
"#,
            built = c.built.display()
        ),
    );
}

/// Material from the disk store runs no command. Unless a helper presents it,
/// it builds no tool either. So the consumer of stored material still runs
/// when the tool fails to build, and no sandbox is kept. If the material then
/// expires during the run, there is no sandbox to refresh in, and the refresh
/// is refused.
#[tokio::test]
async fn stored_material_builds_no_tool() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let c = write_tool(&ws, false);
    write_credential(&ws, &tool_source(), r#"ttl = "1h","#);
    run_on(&ws.engine, "//app:a").await?;
    assert_eq!((lines(&c.built), lines(&c.ran)), (1, 1));
    break_tool(&ws, &c);
    let engine = ws.reopen()?;
    let before = kept_sandboxes(&ws.engine.home).len();
    let got = run_on(&engine, "//app:a").await?;
    assert!(got.starts_with("tool:"), "the stored material: {got}");
    assert_eq!(lines(&c.ran), 1, "stored material ran the command");
    assert_eq!(lines(&c.built), 1, "stored material built the tool");
    assert_eq!(
        kept_sandboxes(&ws.engine.home).len(),
        before,
        "the second engine kept a sandbox"
    );
    lapse_store(&engine.home)?;
    assert_refused_without_sandbox(refresh(&engine).await)?;
    assert_eq!(lines(&c.ran), 1, "the refused refresh ran the command");
    Ok(())
}

/// The store lookup that decides whether to build tools uses the same key as
/// the acquire, which includes the keys of the source's own credentials. So
/// stored material of a source that names a credential still builds no tool.
#[tokio::test]
async fn stored_material_under_a_nested_credential_builds_no_tool() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let c = write_tool(&ws, false);
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "inner", driver = "auth.credential", ttl = "1h",
       sources = [heph.auth.exec(["sh", "-c", "printf '{{\"token\":\"i\"}}'"],
                                 fields = {{"token": "token"}})],
       present = {{"env": {{"INNER": "${{token}}"}}}})
target(name = "t", driver = "auth.credential", ttl = "1h",
       sources = [heph.auth.exec(["{CLI}"], fields = {{"t": "t"}}, tools = ["//tools:cli"],
                                 credentials = ["//auth:inner"])],
       present = {{"env": {{"T": "${{t}}"}}}})
"#
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["printf '%s' \"$T\" > o.txt"])"#,
    );
    run_on(&ws.engine, "//app:a").await?;
    assert_eq!((lines(&c.built), lines(&c.ran)), (1, 1));
    break_tool(&ws, &c);
    let engine = ws.reopen()?;
    let got = run_on(&engine, "//app:a").await?;
    assert!(got.starts_with("tool:"), "the stored material: {got}");
    assert_eq!(lines(&c.ran), 1, "stored material ran the command");
    assert_eq!(lines(&c.built), 1, "stored material built the tool");
    Ok(())
}

/// A helper is the presentation that refreshes during a run. So when a helper
/// presents stored material, the chain walk still builds the tools and keeps
/// the sandbox. When the material expires, the refresh runs there.
#[tokio::test]
async fn stored_material_presented_by_a_helper_prepares_the_kept_sandbox() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let c = write_tool(&ws, false);
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "t", driver = "auth.credential", ttl = "1h",
       sources = [heph.auth.exec(["{CLI}"], fields = {{"token": "t"}}, tools = ["//tools:cli"])],
       present = {{"helper": "k8s.kubernetes",
                  "files": {{"kubeconfig": "command: ${{helper:command}}"}},
                  "env": {{"KUBECONFIG": "${{file:kubeconfig}}"}}}})
"#
        ),
    );
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "o.txt", cache = False,
       credentials = ["//auth:t"], run = ["cat \"$KUBECONFIG\" > o.txt"])"#,
    );
    run_on(&ws.engine, "//app:a").await?;
    assert_eq!((lines(&c.built), lines(&c.ran)), (1, 1));
    let engine = ws.reopen()?;
    let before = kept_sandboxes(&ws.engine.home).len();
    run_on(&engine, "//app:a").await?;
    assert_eq!(lines(&c.ran), 1, "stored material ran the command");
    assert_eq!(
        kept_sandboxes(&ws.engine.home).len(),
        before + 1,
        "the second engine kept a sandbox of its own"
    );
    lapse_store(&engine.home)?;
    engine.forget_credentials();
    let m = crate::credential_refresh::refresh_held(
        &engine,
        "//auth:t",
        crate::credential_refresh::never_acquired(),
    )
    .await
    .context("the refresh")?;
    assert!(
        m.fields
            .get("token")
            .is_some_and(|t| t.starts_with("tool:")),
        "{m:?}"
    );
    assert_eq!(lines(&c.ran), 2, "the refresh ran in the kept sandbox");
    Ok(())
}

/// The sandbox stays when the request that installed it is cancelled. A later
/// refresh, once the run's material has expired, runs the command there.
#[tokio::test]
async fn a_cancelled_winner_does_not_remove_an_installed_sandbox() -> anyhow::Result<()> {
    let (ws, c) = tool_workspace();
    let rs = ws.engine.new_state();
    let addr = heph::htaddr::parse_addr("//app:a")?;
    tokio::time::timeout(
        BOUND,
        Arc::clone(&ws.engine).result_addr(
            rs.clone(),
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        ),
    )
    .await
    .context("the run hung")??;
    rs.ctoken().cancel();
    drop(rs);
    let kept = kept_sandboxes(&ws.engine.home);
    assert_eq!(kept.len(), 1);
    assert!(kept[0].join("bin").join(CLI).exists());
    refresh(&ws.engine).await?;
    assert_eq!(lines(&c.ran), 2);
    Ok(())
}

/// When the first requester is cancelled while its tool builds, nothing
/// remembers the cancellation, and the next request fetches.
#[tokio::test]
async fn a_cancelled_first_fetch_requester_does_not_poison_waiters() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let c = write_tool(&ws, true);
    write_credential(&ws, &tool_source(), "");
    let rs = ws.engine.new_state();
    let addr = heph::htaddr::parse_addr("//app:a")?;
    let first = tokio::spawn({
        let (engine, rs, addr) = (Arc::clone(&ws.engine), rs.clone(), addr.clone());
        async move {
            engine
                .result_addr(rs, &addr, OutputMatcher::All, &ResultOptions::default())
                .await
                .map(|_| ())
        }
    });
    tokio::time::timeout(BOUND, async {
        while lines(&c.built) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("the tool build never started")?;
    rs.ctoken().cancel();
    let res = tokio::time::timeout(BOUND, first)
        .await
        .context("the cancelled request hung")??;
    assert!(res.is_err(), "the cancelled request succeeded");
    assert_eq!(lines(&c.ran), 0, "the cancelled fetch ran the command");
    let got = run_on(&ws.engine, "//app:a").await?;
    assert!(got.starts_with("tool:"), "{got}");
    assert_eq!(lines(&c.ran), 1);
    Ok(())
}

#[tokio::test]
async fn changing_the_credentials_tool_leaves_the_consumers_def_hash_and_hashin_unchanged()
-> anyhow::Result<()> {
    let (ws, _) = tool_workspace();
    let before = (
        def_hash(&ws.engine, "//app:a").await?,
        hashin(&ws.engine, "//app:a").await?,
    );
    let script = ws.dir.path().join("tools/cli.sh");
    let mut body = std::fs::read_to_string(&script)?;
    body.push_str("# another revision\n");
    std::fs::write(&script, body)?;
    let engine = ws.reopen()?;
    let after = (
        def_hash(&engine, "//app:a").await?,
        hashin(&engine, "//app:a").await?,
    );
    assert_eq!(before, after);
    Ok(())
}

/// The command of a source with tools runs in its kept sandbox's `ws/`, not in
/// the checkout, so a file it writes lands there. `${workspace}` in a `run`
/// argument names the workspace root.
#[tokio::test]
async fn a_tools_command_runs_in_its_kept_sandbox_and_reaches_the_workspace_by_token()
-> anyhow::Result<()> {
    let ws = Workspace::new();
    write_script_tool(
        &ws,
        "cwdcli",
        "echo scratch > written.txt\nread -r conf < \"$1\"\nprintf '{\"t\":\"%s|%s\"}' \"$(pwd -P)\" \"$conf\"\n",
        "",
    );
    ws.write_file("conf.txt", "from-workspace\n");
    write_credential(
        &ws,
        r#"heph.auth.exec(["cwdcli", "${workspace}/conf.txt"], fields = {"t": "t"}, tools = ["//cwdcli:cwdcli"])"#,
        "",
    );
    let got = run_on(&ws.engine, "//app:a").await?;
    let kept = kept_sandboxes(&ws.engine.home);
    assert_eq!(kept.len(), 1, "one kept sandbox: {kept:?}");
    let cwd = kept[0].join("ws").canonicalize()?;
    assert_eq!(got, format!("{}|from-workspace", cwd.display()));
    assert!(cwd.join("written.txt").is_file(), "written in the sandbox");
    assert!(
        !ws.dir.path().join("written.txt").exists(),
        "nothing written into the checkout"
    );
    Ok(())
}

/// A tool's `transitive` reaches the credential's command as it reaches a
/// target's. Its tools are on PATH (after the source's own), its runtime deps
/// are in the working directory, and its env is set. When both set the same
/// name, the source's own `env` wins.
#[tokio::test]
async fn a_tools_transitive_tools_deps_and_env_reach_the_command() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_script_tool(&ws, "helper", "echo helped\n", "");
    ws.write_file("data/conf.txt", "from-dep\n");
    write_script_tool(
        &ws,
        "xcli",
        "read -r conf < data/conf.txt\nprintf '{\"t\":\"%s|%s|%s|%s\"}' \"$(helper)\" \"$K\" \"$conf\" \"$MINE\"\n",
        r#"transitive = {"tools": ["//helper:helper"],
                      "deps": ["//@heph/fs:file@f=data/conf.txt"],
                      "env": {"K": "from-transitive", "MINE": "from-transitive"}},"#,
    );
    write_credential(
        &ws,
        r#"heph.auth.exec(["xcli"], fields = {"t": "t"}, tools = ["//xcli:xcli"],
                       env = {"MINE": "from-source"})"#,
        "",
    );
    let got = run_on(&ws.engine, "//app:a").await?;
    assert_eq!(got, "helped|from-transitive|from-dep|from-source");
    Ok(())
}

/// A tool may not pass `PATH` on to a credential's command, whose PATH starts
/// with the tools' `bin/`.
#[tokio::test]
async fn a_tools_transitive_path_is_refused() -> anyhow::Result<()> {
    let ws = Workspace::new();
    write_script_tool(
        &ws,
        "pcli",
        "printf '{\"t\":\"x\"}'\n",
        r#"transitive = {"env": {"PATH": "/elsewhere"}},"#,
    );
    write_credential(
        &ws,
        r#"heph.auth.exec(["pcli"], fields = {"t": "t"}, tools = ["//pcli:pcli"])"#,
        "",
    );
    let e = match run_on(&ws.engine, "//app:a").await {
        Ok(v) => panic!("ran with a transitive PATH: {v}"),
        Err(e) => e,
    };
    assert!(format!("{e:#}").contains("hand down `PATH`"), "{e:#}");
    Ok(())
}
