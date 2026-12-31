//! A `|group` selection names a group its dep declares, for every kind of
//! input. Expansion refuses one that does not, with an error naming the
//! declarer, the input as written, the dep and the groups it declares. If it
//! were accepted, a misspelled selection would key and stage nothing of the
//! dep, without a message. A runner takes no `|group` at all: it is read whole.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;
use crate::group_scoped_keys::{build, build_all, rewrite_build, runs, workspace};

use common::Workspace;
use heph::engine::{OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use heph::pluginexec;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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

/// This holds through a group too: a single-dep group passes `|tpyo` through to
/// its dep, and a named group's member is checked where the group lists it.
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

    // The exact texts matter: agents match on them.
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
/// selection `//xr:r|g` names a declared group. Only the rule that a runner is
/// read whole refuses it.
const RUNNER_R: &str = r#"
target(name = "r", driver = "bash", out = {"g": "runner.json"},
       run = """cat > $OUT_G <<'JSON'
{"version": 1, "fingerprint": "fp-1", "runner": "wrap", "config": {"env": {"XR_MARK": "one"}}}
JSON""")
target(name = "c", driver = "bash", out = "o.txt", runner = "//xr:r|g",
       run = "echo \"$XR_MARK\" > $OUT")
"#;

/// The bash driver, with its runner input relabelled as a plain dep: a driver
/// whose labels expansion cannot trust. The runner host still refuses the
/// `|group`, because the run gives it the ref as declared.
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

/// A runner is read whole: `runner = "//xr:r|g"` fails at expansion, and the
/// error names the consumer. If a driver labels the runner input as a plain
/// dep, expansion does not see a runner, and the runner host refuses it.
///
/// The test reads the engine's own error chain. The failure registry's
/// rendering prefixes the culprit in both cases, which would hide who refused
/// it.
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

// --- A selection on a transparent group names its deps --------------------
//
// Each test reads what a consumer staged (its `$SRC`, as `name=content`
// lines). A test about a key makes two edits in one setup: one that must keep
// the consumer cached and one that must rerun it. So "cached" cannot pass
// because no edit was seen. Run counters are in `@RUNS@` (see the helpers of
// `group_scoped_keys`).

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
/// already selects another group, fails in a real build with this exact text.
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
/// 2 MiB stack. The test sets the size itself: a large `RUST_MIN_STACK` would
/// raise the default, and the test could then never fail.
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

/// Executable members: each output is a script under `bin/` that prints its
/// source. A `tools` consumer runs it by name and the others run it with `sh`.
/// The shape is that of `DEPS_ABC`. `G` lists `:a` and `:b|y` under `lib`, and
/// `:c` under `data`.
const TOOLS_ABC: &str = r#"
target(name = "a", driver = "bash", out = "bin/ta", deps = [file("a.src")],
       run = ["echo >> @RUNS@/a", "mkdir -p bin",
              "printf '#!/bin/sh\\necho %s\\n' \"$(cat $SRC)\" > bin/ta", "chmod +x bin/ta"])
target(name = "b", driver = "bash", out = {"x": "bin/tbx", "y": "bin/tby"},
       deps = {"x": [file("bx.src")], "y": [file("by.src")]},
       run = ["echo >> @RUNS@/b", "mkdir -p bin",
              "printf '#!/bin/sh\\necho %s\\n' \"$(cat $SRC_X)\" > bin/tbx",
              "printf '#!/bin/sh\\necho %s\\n' \"$(cat $SRC_Y)\" > bin/tby",
              "chmod +x bin/tbx bin/tby"])
target(name = "c", driver = "bash", out = "bin/tc", deps = [file("c.src")],
       run = ["echo >> @RUNS@/c", "mkdir -p bin",
              "printf '#!/bin/sh\\necho %s\\n' \"$(cat $SRC)\" > bin/tc", "chmod +x bin/tc"])
target(name = "G", driver = "group", deps = {"lib": [":a", ":b|y"], "data": [":c"]})
"#;

/// `script=output` for each staged script in `$<var>`, sorted, no trailing
/// newline; quoted for a BUILD string.
fn list_staged(var: &str) -> String {
    format!(
        r#"s=$(for f in ${var}; do echo $(basename $f)=$(sh $f); done | sort); printf %s \"$s\" > $OUT"#
    )
}

/// `:G|lib` selects `:a` and `:b|y` whatever kind of input names it: deps
/// and runtime deps stage them, tools put them (and nothing of `:c`) on the
/// `PATH`, and a dep's `transitive` merges them. Every keyed kind keeps its
/// key on an edit to `data`'s `:c` and moves it on an edit to `lib`'s `:a`.
/// `runtime_deps` are in no key, so that consumer reruns on neither.
#[tokio::test]
async fn group_selection_every_input_kind() -> anyhow::Result<()> {
    let srcs = list_staged("SRC");
    let ws = workspace(
        "p",
        &format!(
            r#"{TOOLS_ABC}
target(name = "dk", driver = "bash", out = "dk.txt", deps = [":G|lib"],
       run = ["echo >> @RUNS@/dk", "{srcs}"])
target(name = "rk", driver = "bash", out = "rk.txt", runtime_deps = [":G|lib"],
       run = ["echo >> @RUNS@/rk", "{srcs}"])
target(name = "tk", driver = "bash", out = "tk.txt", tools = [":G|lib"],
       run = ["echo >> @RUNS@/tk",
              "s=$(for t in ta tbx tby tc; do if command -v $t >/dev/null; then echo $t=$($t); fi; done); printf %s \"$s\" > $OUT"])
target(name = "hk", driver = "bash", out = "hk.txt", hash_deps = [":G|lib"],
       run = ["echo >> @RUNS@/hk", "echo h > $OUT"])
target(name = "tr", driver = "bash", out = "tr.txt", run = "echo tr > $OUT",
       transitive = {{"deps": {{"g": [":G|lib"]}}}})
target(name = "xk", driver = "bash", out = "xk.txt", deps = {{"l": [":tr"]}},
       run = ["echo >> @RUNS@/xk", "{}"])
"#,
            list_staged("SRC_G"),
        ),
    );
    for (src, content) in [("a", "a1"), ("bx", "bx1"), ("by", "by1"), ("c", "c1")] {
        ws.write_file(&format!("p/{src}.src"), content);
    }
    let kinds = ["dk", "rk", "tk", "hk", "xk"];
    let addrs = kinds.map(|k| format!("//p:{k}"));
    let addrs: Vec<&str> = addrs.iter().map(String::as_str).collect();
    let first = build_all(&ws, &addrs).await?;
    let outs: Vec<&str> = first.iter().map(|b| b.out.as_str()).collect();
    let lib = "ta=a1\ntby=by1";
    assert_eq!(outs, [lib, lib, lib, "h\n", lib], "{kinds:?}");
    assert_eq!(runs(&ws, "c"), 0, "no kind builds data's dep");

    ws.write_file("p/c.src", "c2");
    let mut with_c = addrs.clone();
    with_c.push("//p:c");
    let second = build_all(&ws, &with_c).await?;
    assert_eq!(runs(&ws, "c"), 1, "the edit to c is real");
    for (i, kind) in kinds.iter().enumerate() {
        assert_eq!(
            second[i].hashin, first[i].hashin,
            "{kind}: data's dep is not lib's key"
        );
        assert_eq!(runs(&ws, kind), 1, "{kind} stays cached");
    }

    ws.write_file("p/a.src", "a2");
    let third = build_all(&ws, &addrs).await?;
    for (i, kind) in kinds.iter().enumerate() {
        if *kind == "rk" {
            assert_eq!(third[i].hashin, first[i].hashin, "a runtime dep is unkeyed");
            assert_eq!(runs(&ws, kind), 1);
            continue;
        }
        assert_ne!(third[i].hashin, first[i].hashin, "{kind}: lib's dep keys");
        assert_eq!(runs(&ws, kind), 2, "{kind} reruns");
    }
    assert_eq!(third[0].out, "ta=a2\ntby=by1");
    Ok(())
}

/// Two consumers of `:G|lib` and `:G|data` on one request of a multi-thread
/// runtime, whichever expands `G` first: each is keyed on its own members.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_named_group_selections() -> anyhow::Result<()> {
    let ws = abc_workspace(&format!(
        "{NAMED_G}{}{}",
        consumer("kl", ":G|lib"),
        consumer("kd", ":G|data"),
    ));
    let addrs = ["//p:kl", "//p:kd"];
    let first = build_all(&ws, &addrs).await?;
    assert_eq!(
        (first[0].out.as_str(), first[1].out.as_str()),
        ("a.txt=a1\nby.txt=by1", "c.txt=c1")
    );

    ws.write_file("p/c.src", "c2");
    let second = build_all(&ws, &addrs).await?;
    assert_eq!(second[0].hashin, first[0].hashin, "kl does not key data");
    assert_ne!(second[1].hashin, first[1].hashin, "kd keys data");
    assert_eq!((runs(&ws, "kl"), runs(&ws, "kd")), (1, 2));

    ws.write_file("p/a.src", "a2");
    let third = build_all(&ws, &addrs).await?;
    assert_ne!(third[0].hashin, second[0].hashin, "kl keys lib");
    assert_eq!(third[1].hashin, second[1].hashin, "kd does not key lib");
    assert_eq!((runs(&ws, "kl"), runs(&ws, "kd")), (2, 2));
    Ok(())
}

/// `heph run <addr> --output …` with a terminal, in process: the options
/// `heph run` builds (a terminal wrapper counting the targets it is handed)
/// and the output selection as the matcher.
async fn run_with_terminal(
    ws: &Workspace,
    addr: &str,
    outputs: &[&str],
    shell: bool,
) -> anyhow::Result<(anyhow::Result<Vec<String>>, usize)> {
    let handed = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&handed);
    let wrapper: heph::engine::InteractiveWrapper =
        Arc::new(move |inner: heph::engine::InteractiveInner| {
            counter.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                let (mut out, mut err) = (tokio::io::sink(), tokio::io::sink());
                inner(None, Some(&mut out), Some(&mut err), None).await?;
                Ok(heph::engine::TerminalUse { streamed: true })
            })
        });
    let opts = ResultOptions {
        shell,
        interactive: Some(wrapper),
        ..ResultOptions::default()
    };
    let matcher = if outputs.is_empty() {
        OutputMatcher::All
    } else {
        OutputMatcher::Exact(outputs.iter().map(|o| (*o).to_owned()).collect())
    };
    let engine = ws.reopen()?;
    let rs = engine.new_state();
    let res = Arc::clone(&engine)
        .result_addr(Arc::clone(&rs), &parse_addr(addr)?, matcher, &opts)
        .await
        .map(|r| {
            common::artifact_paths(&r)
                .iter()
                .filter_map(|p| p.file_name()?.to_str().map(str::to_owned))
                .collect()
        });
    common::drain(rs).await;
    Ok((res, handed.load(Ordering::SeqCst)))
}

/// The terminal and `--shell` count the members a selection takes, not the
/// group's:
///
/// - `--output lib` naming one member keeps the terminal, and the whole group
///   of two drops it.
/// - `--shell` on a two-member selection names those two and not the
///   unselected `:n`.
/// - `--output x --output x` on a single-dep group stages `:d|x` once, as one
///   member that keeps the terminal.
///
/// The test runs in process, with the output matcher and the `ResultOptions`
/// that the CLI makes from these flags.
#[tokio::test]
async fn merge_counts_the_selection() -> anyhow::Result<()> {
    let ws = workspace(
        "p",
        r#"
target(name = "m", driver = "bash", out = "m.txt", cache = False, run = "echo m > $OUT")
target(name = "n", driver = "bash", out = "n.txt", cache = False, run = "echo n > $OUT")
target(name = "d", driver = "bash", out = {"x": "dx.txt", "y": "dy.txt"}, cache = False,
       run = "echo x > $OUT_X; echo y > $OUT_Y")
target(name = "G", driver = "group", deps = {"lib": [":m"], "two": [":m", ":d|x"], "data": [":n"]})
target(name = "S", driver = "group", deps = [":d"])
"#,
    );

    let (paths, handed) = run_with_terminal(&ws, "//p:G", &["lib"], false).await?;
    assert_eq!(
        (paths?, handed),
        (vec!["m.txt".to_owned()], 1),
        "one member"
    );

    let (paths, handed) = run_with_terminal(&ws, "//p:G", &[], false).await?;
    assert_eq!(paths?.len(), 4, "every member, :m under two names");
    assert_eq!(handed, 0, "a group of several is the run's dependencies");

    let (res, handed) = run_with_terminal(&ws, "//p:G", &["two"], true).await?;
    let err = format!(
        "{:#}",
        res.err()
            .ok_or_else(|| anyhow::anyhow!("--shell on two members ran"))?
    );
    assert!(
        err.contains("//p:G is a group with 2 members") && err.contains("members: //p:m, //p:d"),
        "{err}"
    );
    assert!(!err.contains("//p:n"), "{err}");
    assert_eq!(handed, 0);

    let (paths, handed) = run_with_terminal(&ws, "//p:S", &["x", "x"], false).await?;
    assert_eq!(
        (paths?, handed),
        (vec!["dx.txt".to_owned()], 1),
        ":d|x once, keeping the terminal"
    );
    Ok(())
}

/// A member with a `transitive`, `:t` under `data`, and the transitive's
/// source `tx.src`.
const TRANSITIVE_T: &str = r#"
target(name = "tdep", driver = "bash", out = "tx.txt", deps = [file("tx.src")],
       run = "echo >> @RUNS@/tdep; cat $SRC > $OUT")
target(name = "t", driver = "bash", out = "t.txt", deps = [file("t.src")],
       run = "echo >> @RUNS@/t; cat $SRC > $OUT", transitive = {"deps": {"tx": [":tdep"]}})
"#;

/// A workspace over `DEPS_ABC`, `TRANSITIVE_T` and `build`, every source at
/// its first content.
fn transitive_workspace(build: &str) -> Workspace {
    let ws = abc_workspace(&format!("{TRANSITIVE_T}{build}"));
    ws.write_file("p/t.src", "t1");
    ws.write_file("p/tx.src", "tx1");
    ws
}

/// A known limitation: `:G|lib` inherits the `transitive` of every member of
/// `G`, including `:t`, which is under `data`. An edit to what `:t`'s
/// transitive carries reruns the consumer, and stages the new content. An edit
/// to `:t`'s own output does not, because `:t` is not selected.
#[tokio::test]
async fn named_group_transitive_inherited_across_names() -> anyhow::Result<()> {
    let ws = transitive_workspace(
        r#"
target(name = "G", driver = "group", deps = {"lib": [":a"], "data": [":t"]})
target(name = "k", driver = "bash", out = "k.txt", deps = {"lib": [":G|lib"]},
       run = "echo >> @RUNS@/k; printf '%s %s' \"$(cat $SRC_LIB)\" \"$(cat $SRC_TX)\" > $OUT")
"#,
    );
    let first = build(&ws, "//p:k").await?;
    assert_eq!(first.out, "a1 tx1", "data's transitive is staged");
    // `--inputs` says the inherited entry came through `data`, which the
    // consumer did not select.
    let records = key_records(&ws, "//p:k").await?;
    let tdep: Vec<&serde_json::Value> =
        records.iter().filter(|r| r["addr"] == "//p:tdep").collect();
    assert_eq!(
        tdep.iter().map(|r| &r["via"]).collect::<Vec<_>>(),
        [&serde_json::json!({
            "group": "//p:G", "name": "data", "reason": "transitive_all_names"
        })],
        "{records:#?}"
    );
    build(&ws, "//p:t").await?;

    ws.write_file("p/t.src", "t2");
    let second = build_all(&ws, &["//p:k", "//p:t"]).await?;
    assert_eq!(runs(&ws, "t"), 2, "the edit to t reran :t");
    assert_eq!(second[0].hashin, first.hashin, ":t itself is not selected");
    assert_eq!(runs(&ws, "k"), 1);

    ws.write_file("p/tx.src", "tx2");
    let third = build(&ws, "//p:k").await?;
    assert_ne!(third.hashin, first.hashin, "data's transitive is keyed");
    assert_eq!((runs(&ws, "k"), third.out.as_str()), (2, "a1 tx2"));
    Ok(())
}

/// A merged transitive's origin id nests its member's index among `G`'s
/// members (names sorted, each name's deps as listed). The id never reaches the
/// key of an exec or bash consumer. So a dep that moves between `G`'s names
/// keeps a `:G` consumer cached, with the same three members, even when `:t`
/// (which has a `transitive`) gets another index. It still moves the key of a
/// `:G|lib` consumer.
#[tokio::test]
async fn moving_dep_between_names_keeps_a_whole_group_consumer() -> anyhow::Result<()> {
    let build_file = |lib: &str, data: &str| {
        format!(
            r#"{DEPS_ABC}{TRANSITIVE_T}
target(name = "G", driver = "group", deps = {{"lib": [{lib}], "data": [{data}]}})
{}{}"#,
            consumer("kl", ":G|lib"),
            consumer("kall", ":G"),
        )
    };
    let ws = transitive_workspace("");
    rewrite_build(&ws, "p", &build_file(r#"":a""#, r#"":c", ":t""#));
    let addrs = ["//p:kl", "//p:kall"];
    let first = build_all(&ws, &addrs).await?;
    let all = "a.txt=a1\nc.txt=c1\nt.txt=t1";
    assert_eq!(first[1].out, all);

    // data [:t], lib [:a, :c]: `:t` at 0.
    rewrite_build(&ws, "p", &build_file(r#"":a", ":c""#, r#"":t""#));
    let second = build_all(&ws, &addrs).await?;
    assert_eq!(second[1].hashin, first[1].hashin, "the same members");
    assert_eq!((runs(&ws, "kall"), second[1].out.as_str()), (1, all));

    // data [:t, :a], lib [:c]: every member keeps its index.
    rewrite_build(&ws, "p", &build_file(r#"":c""#, r#"":t", ":a""#));
    let third = build_all(&ws, &addrs).await?;
    assert_eq!(third[1].hashin, second[1].hashin, "no member moved");
    assert_eq!(runs(&ws, "kall"), 1);
    assert_ne!(third[0].hashin, second[0].hashin, "lib lost :a");
    assert_eq!(third[0].out, "c.txt=c1");
    Ok(())
}

/// `${read://p:G|lib}` reads what `lib` lists, one file. The merge selects
/// through a single-dep group as expansion does, so `${read://p:S|x}` reads
/// `:b|x`. Each reader stays cached on an edit to
/// what it did not read (`data`'s `:c`, `b|y`) and reruns on what it did.
#[tokio::test]
async fn deferred_read_group_selection() -> anyhow::Result<()> {
    // A read takes one file, so `lib` here is `:a` alone.
    let ws = abc_workspace(
        r#"
target(name = "G", driver = "group", deps = {"lib": [":a"], "data": [":c"]})
target(name = "S", driver = "group", deps = [":b"])
target(name = "rl", driver = "bash", out = "rl.txt",
       run = "echo >> @RUNS@/rl; printf '%s' '${read://p:G|lib}' > $OUT")
target(name = "rs", driver = "bash", out = "rs.txt",
       run = "echo >> @RUNS@/rs; printf '%s' '${read://p:S|x}' > $OUT")
"#,
    );
    let addrs = ["//p:rl", "//p:rs"];
    let first = build_all(&ws, &addrs).await?;
    assert_eq!(
        (first[0].out.as_str(), first[1].out.as_str()),
        ("a1", "bx1")
    );
    // The reads built `lib` alone
    // (`deferred_read_group_builds_only_the_selection`); `:c` is built here
    // so the edit below has a run to count.
    assert_eq!(runs(&ws, "c"), 0);
    build(&ws, "//p:c").await?;
    let before = (runs(&ws, "c"), runs(&ws, "b"));

    ws.write_file("p/c.src", "c2");
    ws.write_file("p/by.src", "by2");
    let second = build_all(&ws, &["//p:rl", "//p:rs", "//p:c", "//p:b"]).await?;
    assert_eq!(
        (runs(&ws, "c"), runs(&ws, "b")),
        (before.0 + 1, before.1 + 1),
        "both edits are real"
    );
    assert_eq!(second[0].hashin, first[0].hashin, "data is not read");
    assert_eq!(second[1].hashin, first[1].hashin, "b|y is not read");
    assert_eq!((runs(&ws, "rl"), runs(&ws, "rs")), (1, 1));

    ws.write_file("p/a.src", "a2");
    ws.write_file("p/bx.src", "bx2");
    let third = build_all(&ws, &addrs).await?;
    assert_ne!(third[0].hashin, first[0].hashin);
    assert_ne!(third[1].hashin, first[1].hashin);
    assert_eq!(
        (third[0].out.as_str(), third[1].out.as_str()),
        ("a2", "bx2")
    );
    assert_eq!((runs(&ws, "rl"), runs(&ws, "rs")), (2, 2));
    Ok(())
}

/// `${read://p:G|lib}` builds what `:G|lib` as a dep builds, and nothing
/// else: `data`'s `:bad` would fail the build, and neither the reader nor
/// the dep consumer runs it.
#[tokio::test]
async fn deferred_read_group_builds_only_the_selection() -> anyhow::Result<()> {
    let ws = abc_workspace(&format!(
        r#"
target(name = "bad", driver = "bash", out = "bad.txt", run = "echo >> @RUNS@/bad; exit 1")
target(name = "G", driver = "group", deps = {{"lib": [":a"], "data": [":bad"]}})
target(name = "rl", driver = "bash", out = "rl.txt",
       run = "echo >> @RUNS@/rl; printf '%s' '${{read://p:G|lib}}' > $OUT")
{}"#,
        consumer("k", ":G|lib"),
    ));
    let read = build(&ws, "//p:rl").await?;
    assert_eq!(read.out, "a1");
    assert_eq!(runs(&ws, "bad"), 0, "the read builds lib alone");

    let dep = build(&ws, "//p:k").await?;
    assert_eq!(dep.out, "a.txt=a1");
    assert_eq!(runs(&ws, "bad"), 0, "as the dep does");
    assert_eq!(runs(&ws, "a"), 1);
    Ok(())
}

/// Through an unnamed single-dep group, a read selects as a dep does: `:S|x`
/// is `:b|x`, and `:T|x` over `group([":S"])` passes through twice. Each reads
/// `b`'s `x`, as the dep `:S|x` stages it, and `:b` runs once.
#[tokio::test]
async fn deferred_read_group_pass_through() -> anyhow::Result<()> {
    let ws = abc_workspace(&format!(
        r#"
target(name = "S", driver = "group", deps = [":b"])
target(name = "T", driver = "group", deps = [":S"])
target(name = "rs", driver = "bash", out = "rs.txt",
       run = "printf '%s' '${{read://p:S|x}}' > $OUT")
target(name = "rt", driver = "bash", out = "rt.txt",
       run = "printf '%s' '${{read://p:T|x}}' > $OUT")
{}"#,
        consumer("k", ":S|x"),
    ));
    let built = build_all(&ws, &["//p:rs", "//p:rt", "//p:k"]).await?;
    let outs: Vec<&str> = built.iter().map(|b| b.out.as_str()).collect();
    assert_eq!(outs, ["bx1", "bx1", "bx.txt=bx1"]);
    assert_eq!(runs(&ws, "b"), 1);
    Ok(())
}

/// The fields of each `warn!` event, as recorded.
#[derive(Clone, Default)]
pub(crate) struct Warnings(pub(crate) Arc<Mutex<Vec<BTreeMap<String, String>>>>);

/// One event's fields: strings as they are, anything else by its `Debug`
/// (a `%display` field's `Debug` is its `Display`).
struct Fields(BTreeMap<String, String>);

impl tracing::field::Visit for Fields {
    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }
}

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Warnings {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        if *event.metadata().level() != tracing::Level::WARN {
            return;
        }
        let mut fields = Fields(BTreeMap::new());
        event.record(&mut fields);
        if let Ok(mut warnings) = self.0.lock() {
            warnings.push(fields.0);
        }
    }
}

/// `:S|x` on `group([":b"])` stages `b|x` alone, but older heph releases staged
/// all of `:b`. For users who upgrade, a warning names the consumer, the input,
/// `S`, `:b` and the groups that are not staged. The warning is meant to stay
/// for one release. `:S` with no selection and `:b|x` directly narrow nothing,
/// so they give no warning.
#[tokio::test]
async fn group_selection_narrowing_warns() -> anyhow::Result<()> {
    use tracing_subscriber::layer::SubscriberExt as _;

    let ws = abc_workspace(&format!(
        r#"target(name = "S", driver = "group", deps = [":b"])
{}{}{}"#,
        consumer("k", ":S|x"),
        consumer("kall", ":S"),
        consumer("kd", ":b|x"),
    ));
    let warnings = Warnings::default();
    let built = {
        // A second live dispatcher, as `resources::clamp_is_logged_once_per_addr_per_request`
        // explains: callsite interest then comes from every live dispatcher.
        let _second = hcore::blocking::set_default(&tracing_subscriber::registry().into());
        let _guard = hcore::blocking::set_default(
            &tracing_subscriber::registry().with(warnings.clone()).into(),
        );
        build_all(&ws, &["//p:k", "//p:kall", "//p:kd"]).await
    }?;
    assert_eq!(built[0].out, "bx.txt=bx1");
    assert_eq!(built[1].out, "bx.txt=bx1\nby.txt=by1");

    let warnings = warnings
        .0
        .lock()
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .clone();
    let narrowed: Vec<_> = warnings
        .iter()
        .filter(|w| w.contains_key("no_longer_staged"))
        .collect();
    assert!(!narrowed.is_empty(), "no narrowing warning: {warnings:?}");
    for w in &narrowed {
        let field = |name: &str| w.get(name).map(String::as_str);
        assert_eq!(
            (
                field("consumer"),
                field("input"),
                field("group"),
                field("dep"),
                field("selected"),
                field("no_longer_staged"),
            ),
            (
                Some("//p:k"),
                Some("//p:S|x"),
                Some("//p:S"),
                Some("//p:b"),
                Some("x"),
                Some(r#"["y"]"#),
            ),
            "{w:?}"
        );
    }
    Ok(())
}

/// The `inputs` of `heph inspect hashin --inputs --json` for `addr`, on a
/// fresh engine, checked to describe the very key `inspect hashin` prints.
async fn key_records(ws: &Workspace, addr: &str) -> anyhow::Result<Vec<serde_json::Value>> {
    let engine = ws.reopen()?;
    let rs = engine.new_state();
    let addr = parse_addr(addr)?;
    let report = Arc::clone(&engine).key_report(rs.clone(), &addr).await?;
    let meta = Arc::clone(&engine).meta(rs, &addr).await?;
    assert_eq!(report.hashin, meta.hashin, "the records' key is the key");
    let serde_json::Value::Array(inputs) = serde_json::to_value(&report.inputs)? else {
        anyhow::bail!("inputs serialize as a list");
    };
    Ok(inputs)
}

/// `--inputs` also says what the key holds of the target itself, so an edit of
/// an output shows as one.
#[tokio::test]
async fn inspect_hashin_shows_the_targets_own_parts() -> anyhow::Result<()> {
    let ws = abc_workspace(
        r#"
target(name = "k", driver = "bash", out = {"bin": "k.txt"}, support_files = "s.txt",
       env = {"C": "${resource:cpu}"}, run = "echo $C > $OUT_BIN; echo > s.txt")
"#,
    );
    let engine = ws.reopen()?;
    let report = Arc::clone(&engine)
        .key_report(engine.new_state(), &parse_addr("//p:k")?)
        .await?;
    assert_eq!(report.driver, "bash");
    assert!(!report.def_hash.is_empty());
    assert_eq!(
        serde_json::json!([report.references, report.outputs, report.support_files]),
        serde_json::json!([
            [{"kind": "resource", "text": "${resource:cpu}"}],
            [{"group": "bin", "paths": [{"kind": "file", "path": "p/k.txt", "collect": true}]}],
            [{"kind": "file", "path": "p/s.txt", "collect": true}],
        ])
    );
    Ok(())
}

/// `--inputs` lists, per hashed input, where it came from, its selection, each
/// entry keyed with its reason, and each output group skipped. `via` is the
/// outermost selection: with `G{lib: [:H]}` and `H[:a, :b|y]`, `:a` is via
/// `//p:G|lib`. The command's unit test
/// `without_inputs_the_record_is_unchanged` covers a run without `--inputs`.
#[tokio::test]
async fn inspect_hashin_json_lists_key_records() -> anyhow::Result<()> {
    let ws = abc_workspace(
        r#"
target(name = "H", driver = "group", deps = [":a", ":b|y"])
target(name = "G", driver = "group", deps = {"lib": [":H"], "data": [":c"]})
target(name = "k", driver = "bash", out = "k.txt", deps = {"lib": [":G|lib"], "own": [":b"]},
       run = "echo >> @RUNS@/k; cat $SRC_LIB > $OUT")
"#,
    );
    let records = key_records(&ws, "//p:k").await?;
    // The hashouts are content: each is present, then left out of the shape.
    let shape: Vec<serde_json::Value> = records
        .iter()
        .map(|r| {
            let mut r = r.clone();
            for e in r["keyed"].as_array_mut().into_iter().flatten() {
                assert!(e["hashout"].as_str().is_some_and(|h| !h.is_empty()), "{e}");
                e.as_object_mut().map(|e| e.remove("hashout"));
            }
            r
        })
        .collect();
    let via_lib = serde_json::json!({"group": "//p:G", "name": "lib", "reason": "selected"});
    let input = |addr: &str,
                 via: &serde_json::Value,
                 selection: &str,
                 keyed: &[(&str, &str)],
                 skipped: &[&str]| {
        serde_json::json!({
            "addr": addr,
            "address_keyed": false,
            "mode": "standard",
            "via": via,
            // `G`'s members take the id of the consumer's own dep on it.
            "origin_id": if via.is_null() { "dep|own" } else { "dep|lib" },
            "staged": true,
            "staging": "copied",
            "unpack_root": null,
            "role": "dep",
            "annotations": {},
            "selection": selection,
            "selected_group": (selection != "all").then_some(selection),
            "filters": [],
            "filters_ignored_by_content": false,
            "keyed_on": "output",
            "keyed": keyed.iter().map(|(group, reason)| serde_json::json!({
                "group": group, "kind": "output", "reason": reason,
            })).collect::<Vec<_>>(),
            "skipped": skipped.iter().map(|group| serde_json::json!({
                "group": group, "reason": "not_selected",
            })).collect::<Vec<_>>(),
        })
    };
    let mut want = vec![
        input("//p:a", &via_lib, "all", &[("", "all_groups")], &[]),
        input("//p:b", &via_lib, "y", &[("y", "selected_group")], &["x"]),
        input(
            "//p:b",
            &serde_json::Value::Null,
            "all",
            &[("x", "all_groups"), ("y", "all_groups")],
            &[],
        ),
    ];
    let key = |v: &serde_json::Value| v.to_string();
    let mut got = shape;
    got.sort_by_key(key);
    want.sort_by_key(key);
    assert_eq!(got, want, "{records:#?}");
    Ok(())
}
