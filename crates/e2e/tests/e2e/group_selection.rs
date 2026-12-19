//! A `|group` selection names a group its dep declares, for every kind of
//! input (K3, `group-scoped-dep-keys.md`): expansion refuses one that does not,
//! with an error naming the declarer, the input as written, the dep and the
//! groups it declares. Accepted, a typo'd selection would key and stage
//! nothing of the dep, and say nothing. A runner takes no `|group` at all
//! (D3): it is read whole.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use common::Workspace;
use heph::pluginexec;

/// `:a` declares two output groups, `bin` and `data`.
const DEP_A: &str = r#"
target(name = "a", driver = "bash", out = {"bin": "bin.txt", "data": "data.txt"},
       run = "echo b > $OUT_BIN; echo d > $OUT_DATA")
"#;

/// Build `addr` and return its error, rendered with its chain.
async fn build_err(ws: &htestkit::Workspace, addr: &str) -> anyhow::Result<String> {
    match ws.run(addr).await {
        Ok(_) => anyhow::bail!("{addr} built; want a refusal"),
        Err(e) => Ok(format!("{e:#}")),
    }
}

// TODO(group-scoped-dep-keys D13): `hash_deps = [":G|tpyo"]` through a
// single-dep `G`, and a typo'd member group inside a *named* group, join this
// table with `select`.
#[tokio::test]
async fn undeclared_group_fails_for_every_input_kind() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "p",
        &format!(
            "{DEP_A}{}",
            r#"
target(name = "hash", driver = "bash", out = "o.txt", hash_deps = [":a|tpyo"],
       run = "echo > $OUT")
target(name = "dep", driver = "bash", out = "o.txt", deps = [":a|tpyo"],
       run = "echo > $OUT")
target(name = "rt", driver = "bash", out = "o.txt", runtime_deps = [":a|tpyo"],
       run = "echo > $OUT")
target(name = "tool", driver = "bash", out = "o.txt", tools = [":a|tpyo"],
       run = "echo > $OUT")
target(name = "read", driver = "exec", out = "o.txt",
       run = ["sh", "-c", "printf '%s' '${read://p:a|tpyo}' > o.txt"])
target(name = "G", driver = "group", deps = [":a|tpyo"])
target(name = "member", driver = "bash", out = "o.txt", deps = [":G"],
       run = "echo > $OUT")
target(name = "near", driver = "bash", out = "o.txt", hash_deps = [":a|dat"],
       run = "echo > $OUT")
"#
        ),
    );

    // The pinned texts: agents match on them.
    let cases = [
        (
            "//p:hash",
            r#"//p:hash: input "//p:a|tpyo" in `hash_deps`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
        ),
        (
            "//p:dep",
            r#"//p:dep: input "//p:a|tpyo" in `deps`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
        ),
        (
            "//p:rt",
            r#"//p:rt: input "//p:a|tpyo" in `runtime_deps`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
        ),
        (
            "//p:tool",
            r#"//p:tool: input "//p:a|tpyo" in `tools`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
        ),
        (
            "//p:read",
            r#"//p:read: input "//p:a|tpyo" in `${read://}`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
        ),
        // A group member is checked where the group lists it: the group is
        // the declarer.
        (
            "//p:member",
            r#"//p:G: input "//p:a|tpyo" in `deps`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
        ),
        (
            "//p:near",
            r#"//p:near: input "//p:a|dat" in `hash_deps`: //p:a declares no output group "dat" (it declares "bin", "data"); did you mean "data"?"#,
        ),
    ];
    for (addr, want) in cases {
        let err = build_err(&ws, addr).await?;
        assert!(
            err.contains(want),
            "{addr}: want the pinned refusal\n  {want}\ngot\n  {err}"
        );
    }

    // No hint when nothing is near: the message ends at the declared groups.
    let err = build_err(&ws, "//p:hash").await?;
    assert!(!err.contains("did you mean"), "no near group; got {err}");
    Ok(())
}

/// The runner refusal's text without its consumer: what the runner host says.
const RUNNER_GROUP_REFUSAL: &str = r#"runner "//xr:r|g" selects output group "g": a runner is read whole, so it takes no |group; name it "//xr:r""#;

/// A runner `//xr:r` whose `runner.json` is its output group `g`, so the
/// selection `//xr:r|g` names a declared group and only D3 refuses it.
const RUNNER_R: &str = r#"
target(name = "r", driver = "bash", out = {"g": "runner.json"},
       run = """cat > $OUT_G <<'JSON'
{"version": 1, "fingerprint": "fp-1", "runner": "wrap", "config": {"env": {"XR_MARK": "one"}}}
JSON""")
target(name = "c", driver = "bash", out = "o.txt", runner = "//xr:r|g",
       run = "echo \"$XR_MARK\" > $OUT")
"#;

/// The bash driver, with its runner input relabelled a plain dep: a driver
/// whose labels expansion cannot trust. The runner host refuses the `|group`
/// anyway, since the run hands it the ref as declared.
struct RelabelRunner(pluginexec::Driver);

#[async_trait::async_trait]
impl heph::engine::driver_managed::ManagedDriver for RelabelRunner {
    fn config(
        &self,
        req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        heph::engine::driver_managed::ManagedDriver::config(&self.0, req)
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        heph::engine::driver_managed::ManagedDriver::schema(&self.0)
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        use hplugin::driver::targetdef::InputOrigin;
        let mut res =
            heph::engine::driver_managed::ManagedDriver::parse(&self.0, req, ctoken).await?;
        for input in &mut res.target_def.inputs {
            if input.origin == InputOrigin::Runner {
                input.origin = InputOrigin::Deps;
            }
        }
        Ok(res)
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        heph::engine::driver_managed::ManagedDriver::apply_transitive(&self.0, req, ctoken).await
    }
    async fn run<'a, 'io>(
        &self,
        req: heph::engine::driver_managed::ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<heph::engine::driver_managed::ManagedRunResponse> {
        heph::engine::driver_managed::ManagedDriver::run(&self.0, req, ctoken).await
    }
}

/// A runner is read whole (D3): `runner = "//xr:r|g"` fails at expansion,
/// naming the consumer; and a driver that labels the runner input a plain
/// dep (so expansion does not see a runner) still fails, at the runner host.
///
/// Read from the engine's own error chain: the failure registry's rendering
/// prefixes the culprit either way, which would hide who refused it.
#[tokio::test]
async fn runner_group_selection_refused() -> anyhow::Result<()> {
    async fn engine_err(ws: &htestkit::Workspace) -> anyhow::Result<String> {
        let rs = ws.engine.new_state();
        let res = std::sync::Arc::clone(&ws.engine)
            .result_addr(
                rs,
                &heph::htaddr::parse_addr("//xr:c")?,
                heph::engine::OutputMatcher::All,
                &heph::engine::ResultOptions::default(),
            )
            .await;
        match res {
            Ok(_) => anyhow::bail!("//xr:c built; want a refusal"),
            Err(e) => Ok(format!("{e:#}")),
        }
    }
    let expansion = format!("//xr:c: {RUNNER_GROUP_REFUSAL}");

    let ws = Workspace::new();
    ws.write_build_file("xr", RUNNER_R);
    let err = engine_err(&ws).await?;
    // Located at the consumer's `runner` option.
    let located = format!("xr/BUILD:6:52: {expansion}");
    assert!(
        err.contains(&located),
        "want the pinned expansion refusal\n  {located}\ngot\n  {err}"
    );
    // The rendered failure, as the CLI prints it.
    let err = build_err(&ws, "//xr:c").await?;
    assert!(err.contains(&expansion), "got\n  {err}");

    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(RelabelRunner(
            pluginexec::Driver::new_bash().with_host_path(),
        )))
        .build()?;
    ws.write_build_file("xr", RUNNER_R);
    // The host's text names no consumer and no location: the run failed on
    // it, and expansion did not refuse it.
    let err = engine_err(&ws).await?;
    assert_eq!(
        err,
        format!("target failed: //xr:c: {RUNNER_GROUP_REFUSAL}"),
        "want the host's refusal"
    );
    Ok(())
}
