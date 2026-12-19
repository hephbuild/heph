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
use crate::group_scoped_keys::{build, build_all, rewrite_build, runs, workspace};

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

/// Through a group too: a single-dep group passes `|tpyo` through to its dep
/// (D13), and a named group's member is checked where the group lists it.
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
target(name = "S", driver = "group", deps = [":a"])
target(name = "single", driver = "bash", out = "o.txt", hash_deps = [":S|tpyo"],
       run = "echo > $OUT")
target(name = "N", driver = "group", deps = {"lib": [":a|tpyo"]})
target(name = "named", driver = "bash", out = "o.txt", deps = [":N|lib"],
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
        (
            "//p:single",
            // Passed through to the dep as the group lists it, so the group
            // is the declarer, as for a member.
            r#"//p:single: //p:S: input "//p:a|tpyo" in `deps`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
        ),
        (
            "//p:named",
            r#"//p:N: input "//p:a|tpyo" in `deps`: //p:a declares no output group "tpyo" (it declares "bin", "data")"#,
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

// --- D13: a selection on a transparent group names its deps ---------------
//
// Each test reads what a consumer staged (its `$SRC`, as `name=content`
// lines) and, where a key is at stake, both directions in one setup: an edit
// that must keep it cached and one that must rerun it, so "cached" cannot
// pass because no edit was seen. Run counters are in `@RUNS@`
// (`group_scoped_keys`'s helpers).

/// The members: `:a` one output, `:b` two groups `x` and `y`, `:c` one
/// output, each a copy of its own source file and each counting its runs.
const DEPS_ABC: &str = r#"
target(name = "a", driver = "bash", out = "a.txt", deps = [file("a.src")],
       run = "echo >> @RUNS@/a; cat $SRC > $OUT")
target(name = "b", driver = "bash", out = {"x": "bx.txt", "y": "by.txt"},
       deps = {"x": [file("bx.src")], "y": [file("by.src")]},
       run = "echo >> @RUNS@/b; cat $SRC_X > $OUT_X; cat $SRC_Y > $OUT_Y")
target(name = "c", driver = "bash", out = "c.txt", deps = [file("c.src")],
       run = "echo >> @RUNS@/c; cat $SRC > $OUT")
"#;

/// A consumer `name` of `dep` that writes what it was staged, one
/// `file=content` line per file, sorted, with no trailing newline, and counts
/// its runs.
fn consumer(name: &str, dep: &str) -> String {
    format!(
        r#"
target(name = "{name}", driver = "bash", out = "{name}.txt", deps = ["{dep}"],
       run = "echo >> @RUNS@/{name}; s=$(for f in $SRC; do echo $(basename $f)=$(cat $f); done | sort); printf %s \"$s\" > $OUT")
"#
    )
}

/// A workspace over `DEPS_ABC` plus `build`, every source at its first
/// content.
fn abc_workspace(build: &str) -> Workspace {
    let ws = workspace("p", &format!("{DEPS_ABC}{build}"));
    for (src, content) in [("a", "a1"), ("bx", "bx1"), ("by", "by1"), ("c", "c1")] {
        ws.write_file(&format!("p/{src}.src"), content);
    }
    ws
}

/// `G` with named deps: `lib` is `:a` and `:b|y`, `data` is `:c`.
const NAMED_G: &str = r#"
target(name = "G", driver = "group", deps = {"lib": [":a", ":b|y"], "data": [":c"]})
"#;

/// `:G|lib` stages and keys `:a` and `:b|y` only: an edit to `:c` (under
/// `data`) keeps the consumer cached, an edit to `:a` reruns it.
#[tokio::test]
async fn named_group_selects_listed_deps() -> anyhow::Result<()> {
    let ws = abc_workspace(&format!("{NAMED_G}{}", consumer("k", ":G|lib")));
    let first = build(&ws, "//p:k").await?;
    assert_eq!(first.out, "a.txt=a1\nby.txt=by1", "lib's deps, as listed");
    assert_eq!(runs(&ws, "c"), 0, ":G|lib does not build data's dep");
    build(&ws, "//p:c").await?;

    ws.write_file("p/c.src", "c2");
    let built = build_all(&ws, &["//p:k", "//p:c"]).await?;
    assert_eq!(runs(&ws, "c"), 2, "the edit to c reran :c");
    assert_eq!(built[0].hashin, first.hashin, "data's dep is not lib's key");
    assert_eq!(runs(&ws, "k"), 1, "the consumer stays cached");

    ws.write_file("p/a.src", "a2");
    let third = build(&ws, "//p:k").await?;
    assert_ne!(third.hashin, first.hashin, "lib's dep moved the key");
    assert_eq!(
        (runs(&ws, "k"), third.out.as_str()),
        (2, "a.txt=a2\nby.txt=by1")
    );
    Ok(())
}

/// `:G` with no selector takes every dep under every name, each as written:
/// an edit to `:c` reruns it, an edit to `:b`'s unlisted group `x` does not.
#[tokio::test]
async fn named_group_no_selector_takes_all() -> anyhow::Result<()> {
    let ws = abc_workspace(&format!("{NAMED_G}{}", consumer("k", ":G")));
    let first = build(&ws, "//p:k").await?;
    assert_eq!(first.out, "a.txt=a1\nby.txt=by1\nc.txt=c1");

    ws.write_file("p/bx.src", "bx2");
    let built = build_all(&ws, &["//p:k", "//p:b"]).await?;
    assert_eq!(runs(&ws, "b"), 2, "the edit to bx reran :b");
    assert_eq!(built[0].hashin, first.hashin, ":b|y is what G lists");
    assert_eq!(runs(&ws, "k"), 1);

    ws.write_file("p/c.src", "c2");
    let third = build(&ws, "//p:k").await?;
    assert_ne!(third.hashin, first.hashin, "data's dep is in :G's key");
    assert_eq!(
        (runs(&ws, "k"), third.out.as_str()),
        (2, "a.txt=a1\nby.txt=by1\nc.txt=c2")
    );
    Ok(())
}

/// Moving `:c` from `data` to `lib` moves a `:G|lib` consumer's key and
/// leaves a `:G` consumer's alone: no member has a `transitive`, so the
/// names reach no key.
#[tokio::test]
async fn moving_dep_between_names_moves_key() -> anyhow::Result<()> {
    let build_file = |lib: &str, data: &str| {
        format!(
            r#"target(name = "G", driver = "group", deps = {{"lib": [{lib}], "data": [{data}]}})
{}{}"#,
            consumer("kl", ":G|lib"),
            consumer("kall", ":G"),
        )
    };
    let ws = abc_workspace(&build_file(r#"":a""#, r#"":c", ":b|y""#));
    let first = build_all(&ws, &["//p:kl", "//p:kall"]).await?;
    assert_eq!(first[0].out, "a.txt=a1");

    rewrite_build(
        &ws,
        "p",
        &format!("{DEPS_ABC}{}", build_file(r#"":a", ":c""#, r#"":b|y""#)),
    );
    let second = build_all(&ws, &["//p:kl", "//p:kall"]).await?;
    assert_ne!(second[0].hashin, first[0].hashin, ":c joined lib");
    assert_eq!(
        (runs(&ws, "kl"), second[0].out.as_str()),
        (2, "a.txt=a1\nc.txt=c1")
    );
    assert_eq!(
        second[1].hashin, first[1].hashin,
        ":G's members are the same three"
    );
    assert_eq!(runs(&ws, "kall"), 1, "and its consumer stays cached");
    Ok(())
}

/// `group([":b"])`: `:S|x` passes through to `:b|x`, staging what a consumer
/// of `:b|x` stages; it reruns on an edit to `b|x`, not to `b|y`.
#[tokio::test]
async fn single_dep_group_passes_through() -> anyhow::Result<()> {
    let ws = abc_workspace(&format!(
        r#"target(name = "S", driver = "group", deps = [":b"])
{}{}"#,
        consumer("k", ":S|x"),
        consumer("kd", ":b|x"),
    ));
    let first = build_all(&ws, &["//p:k", "//p:kd"]).await?;
    assert_eq!(first[0].out, "bx.txt=bx1");
    assert_eq!(first[0].out, first[1].out, ":S|x stages what :b|x does");

    ws.write_file("p/by.src", "by2");
    let built = build_all(&ws, &["//p:k", "//p:b"]).await?;
    assert_eq!(runs(&ws, "b"), 2, "the edit to by reran :b");
    assert_eq!(built[0].hashin, first[0].hashin, "b|y is not selected");
    assert_eq!(runs(&ws, "k"), 1);

    ws.write_file("p/bx.src", "bx2");
    let third = build(&ws, "//p:k").await?;
    assert_ne!(third.hashin, first[0].hashin);
    assert_eq!((runs(&ws, "k"), third.out.as_str()), (2, "bx.txt=bx2"));
    Ok(())
}

/// `:S|z` through a single-dep group whose dep declares no `z` fails with the
/// undeclared-group refusal, naming the dep: `:S|z` is `:b|z`, as `S` lists
/// it.
#[tokio::test]
async fn single_dep_group_undeclared_fails() -> anyhow::Result<()> {
    let ws = abc_workspace(&format!(
        r#"target(name = "S", driver = "group", deps = [":b"])
{}"#,
        consumer("k", ":S|z"),
    ));
    let err = build_err(&ws, "//p:k").await?;
    let want = r#"//p:k: //p:S: input "//p:b|z" in `deps`: //p:b declares no output group "z" (it declares "x", "y")"#;
    assert!(err.contains(want), "want\n  {want}\ngot\n  {err}");
    Ok(())
}

/// Through nested groups: `G1 = group([":H1"])`, `H1 = group([":b"])`, so
/// `:G1|x` is `:b|x`; with `H2` named, `:G2|x` selects `H2`'s name `x`; and
/// a named group listing a transparent `:H3` expands `H3` whole.
#[tokio::test]
async fn nested_group_selection() -> anyhow::Result<()> {
    let ws = abc_workspace(&format!(
        r#"
target(name = "H1", driver = "group", deps = [":b"])
target(name = "G1", driver = "group", deps = [":H1"])
target(name = "H2", driver = "group", deps = {{"x": [":c"], "y": [":b|y"]}})
target(name = "G2", driver = "group", deps = [":H2"])
target(name = "H3", driver = "group", deps = [":a", ":b|x"])
target(name = "N", driver = "group", deps = {{"lib": [":H3"], "data": [":c"]}})
{}{}{}"#,
        consumer("k1", ":G1|x"),
        consumer("k2", ":G2|x"),
        consumer("k3", ":N|lib"),
    ));
    let first = build_all(&ws, &["//p:k1", "//p:k2", "//p:k3"]).await?;
    assert_eq!(first[0].out, "bx.txt=bx1", ":G1|x is :b|x");
    assert_eq!(first[1].out, "c.txt=c1", ":G2|x is H2's x");
    assert_eq!(first[2].out, "a.txt=a1\nbx.txt=bx1", "H3 whole");

    ws.write_file("p/by.src", "by2");
    let built = build_all(&ws, &["//p:k1", "//p:b"]).await?;
    assert_eq!(runs(&ws, "b"), 2, "the edit to by reran :b");
    assert_eq!(built[0].hashin, first[0].hashin, "b|y is not selected");
    assert_eq!(runs(&ws, "k1"), 1);

    ws.write_file("p/bx.src", "bx2");
    let third = build(&ws, "//p:k1").await?;
    assert_ne!(third.hashin, first[0].hashin);
    assert_eq!((runs(&ws, "k1"), third.out.as_str()), (2, "bx.txt=bx2"));
    Ok(())
}

/// A selection on a group of several unnamed deps, or on a single dep that
/// already selects another group, fails through the real wiring with the
/// pinned text.
#[tokio::test]
async fn unnamed_multi_dep_group_selection_fails() -> anyhow::Result<()> {
    let ws = abc_workspace(&format!(
        r#"
target(name = "G", driver = "group", deps = [":a", ":c"])
target(name = "Y", driver = "group", deps = [":b|y"])
{}{}"#,
        consumer("k", ":G|x"),
        consumer("ky", ":Y|x"),
    ));
    let cases = [
        (
            "//p:k",
            r#"//p:k: input "//p:G|x": //p:G is a transparent group with 2 unnamed deps, so |x has nothing to select. Name them in //p:G: group(deps = {"x": [...]}), or select on a member directly (//p:a|x)."#,
        ),
        (
            "//p:ky",
            r#"//p:ky: input "//p:Y|x": //p:Y's only dep is "//p:b|y", which already selects |y. Use //p:Y (it already means |y), or change the dep in //p:Y to //p:b."#,
        ),
    ];
    for (addr, want) in cases {
        let err = build_err(&ws, addr).await?;
        assert!(err.contains(want), "{addr}: want\n  {want}\ngot\n  {err}");
    }
    Ok(())
}

/// A pass-through cycle (`G → H → G`) is refused, not walked forever.
#[tokio::test]
async fn select_cycle_errors() -> anyhow::Result<()> {
    let ws = abc_workspace(&format!(
        r#"
target(name = "G", driver = "group", deps = [":H"])
target(name = "H", driver = "group", deps = [":G"])
{}"#,
        consumer("k", ":G|x"),
    ));
    let err = tokio::time::timeout(std::time::Duration::from_secs(120), build_err(&ws, "//p:k"))
        .await
        .map_err(|elapsed| anyhow::anyhow!("//p:k hung on a group cycle: {elapsed}"))??;
    let want = "//p:k: cyclic dependency detected: //p:G → //p:H → //p:G";
    assert!(
        err.contains(want),
        "want the cycle refusal\n  {want}\ngot\n  {err}"
    );
    Ok(())
}

/// A 200-level chain of single-dep groups passes `|x` all the way down, on a
/// 2 MiB stack (pinned: `RUST_MIN_STACK` would make the default
/// unfalsifiable).
#[test]
fn select_deep_chain() -> anyhow::Result<()> {
    const N: usize = 200;
    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(|| -> anyhow::Result<()> {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(async {
                let mut chain = String::new();
                for i in 0..N {
                    let next = if i + 1 < N {
                        format!(":g{}", i + 1)
                    } else {
                        ":b".to_owned()
                    };
                    chain.push_str(&format!(
                        "target(name = \"g{i}\", driver = \"group\", deps = [\"{next}\"])\n"
                    ));
                }
                let ws = abc_workspace(&format!("{chain}{}", consumer("k", ":g0|x")));
                let built = build(&ws, "//p:k").await?;
                assert_eq!(built.out, "bx.txt=bx1", ":g0|x is :b|x");
                Ok(())
            })
        })?
        .join()
        .map_err(|panic| anyhow::anyhow!("deep-chain thread panicked: {panic:?}"))?
}

/// A filter on a transparent group's reference fails at expansion, selected
/// or not: the group has no outputs of its own to filter.
#[tokio::test]
async fn filters_on_transparent_group_refused() -> anyhow::Result<()> {
    let ws = abc_workspace(&format!(
        r#"
target(name = "G", driver = "group", deps = [":a", ":c"])
target(name = "S", driver = "group", deps = [":b"])
{}{}"#,
        consumer("kf", ":G[a.txt]"),
        consumer("kxf", ":S|x[bx.txt]"),
    ));
    for (addr, input, group) in [
        ("//p:kf", "//p:G[a.txt]", "//p:G"),
        ("//p:kxf", "//p:S|x[bx.txt]", "//p:S"),
    ] {
        let want = format!(
            "{addr}: input \"{input}\": {group} is a transparent group, which has no outputs \
             of its own to filter. Filter its members in {group}, or depend on a member \
             directly with the filter."
        );
        let err = build_err(&ws, addr).await?;
        assert!(err.contains(&want), "want\n  {want}\ngot\n  {err}");
    }
    Ok(())
}
