#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! The approval gate end to end: a gated target's request names where each
//! notice's text is kept — artifacts in the local store, or a source file in
//! the workspace — and never carries or writes the text itself. Every reader,
//! the live view included, reads it from there through one capped reader
//! (`read_notice_from_store`). A `cache = False` input is spilled into the
//! durable store before the gate asks, so it reads like any other.

use anyhow::Context as _;
use async_trait::async_trait;
use hcore::approval_notice::{NoticeOrigin, NoticeRoots, NoticeSource};
use hcore::hasync::StdCancellationToken;
use hcore::process::Exit;
use heph::engine::approval::{
    ApprovalHandler, ApprovalRequest, read_notice_capped, read_notice_from_store,
};
use heph::engine::error::ApprovalDeniedError;
use heph::engine::{
    Config, Engine, InvocationId, InvokeOutcome, InvokeRequest, OutputMatcher, PrepareRequest,
    ResultOptions,
};
use heph::htaddr::parse_addr;
use heph::{pluginbuildfile, pluginexec};
use hplugin::driver::EndpointBinding;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};

/// What the handler saw: the request, and each notice as it read it from the
/// store while the gate was pending.
struct Seen {
    req: ApprovalRequest,
    texts: Vec<Option<String>>,
}

/// Reads every notice while the gate waits on it — what the live view does —
/// then approves, keeping what it saw for the test.
struct Recording {
    cap: Option<usize>,
    seen: Mutex<Vec<Seen>>,
}

fn read_all(
    roots: &NoticeRoots,
    sources: &[Vec<NoticeSource>],
    cap: Option<usize>,
) -> Vec<Option<String>> {
    sources
        .iter()
        .map(|s| match cap {
            Some(cap) => read_notice_capped(roots, s, cap),
            None => read_notice_from_store(roots, s),
        })
        .collect()
}

#[async_trait]
impl ApprovalHandler for Recording {
    async fn request_approval(
        &self,
        req: ApprovalRequest,
        _ctoken: &StdCancellationToken,
    ) -> anyhow::Result<bool> {
        let roots = req.roots.clone();
        let sources: Vec<_> = req.notices.iter().map(|n| n.sources.clone()).collect();
        let cap = self.cap;
        let texts = tokio::task::spawn_blocking(move || read_all(&roots, &sources, cap)).await?;
        self.seen
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Seen { req, texts });
        Ok(true)
    }
}

fn engine(root: &Path) -> anyhow::Result<Arc<Engine>> {
    let mut e = Engine::new(Config::for_tests(root.to_path_buf()))?;
    let r = root.to_path_buf();
    e.register_provider(move |init| {
        Box::new(pluginbuildfile::Provider::new(
            r,
            init.runtime.clone(),
            Arc::clone(&init.functions),
        ))
    })?;
    e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))?;
    e.register_driver(|_| Box::new(heph::plugintemplate::Driver))?;
    let e = Arc::new(e);
    e.install_exec_runner_host();
    Ok(e)
}

/// `//p:push`, gated on a notice rendered from `//p:plan`, whose target
/// arguments are `plan_args`.
fn build_file(plan_args: &str) -> String {
    format!(
        r#"
target(
    name = "plan",
    driver = "bash",
    run = "printf 'push api:prod\n' > $OUT",
    out = "plan.txt",{plan_args}
)

target(
    name = "push",
    driver = "bash",
    deps = {{"plan": ":plan"}},
    run = "echo pushed > $OUT",
    out = "out.txt",
    approval = {{"required": True, "notice": ["plan"]}},
)
"#
    )
}

/// Run `//p:push` in a workspace with `build`, the handler reading notices
/// capped at `cap` (the default cap when `None`), and return the engine (still
/// alive, as a running build is while a viewer reads) and what the handler saw.
async fn gated_run(
    ws: &Path,
    build: &str,
    cap: Option<usize>,
) -> anyhow::Result<(Arc<Engine>, Seen)> {
    std::fs::create_dir_all(ws.join("p"))?;
    std::fs::write(ws.join("p/BUILD"), build)?;
    let engine = engine(ws)?;
    let handler = Arc::new(Recording {
        cap,
        seen: Mutex::new(Vec::new()),
    });
    let rs = engine.new_state_full(
        true,
        None,
        hcore::pending::Pending::new_counter(),
        Engine::DEFAULT_LOG_TAIL_LINES,
        Some(handler.clone()),
    );
    Arc::clone(&engine)
        .result_addr(
            rs,
            &parse_addr("//p:push")?,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    let mut seen =
        std::mem::take(&mut *handler.seen.lock().unwrap_or_else(PoisonError::into_inner));
    assert_eq!(seen.len(), 1, "one gate, one request");
    Ok((engine, seen.remove(0)))
}

/// The handler (the live view) reads the notice from the store while the
/// gate waits, and the gate writes no notice anywhere under heph's home.
#[tokio::test]
async fn the_live_view_reads_the_notice_from_the_store_and_nothing_is_written() -> anyhow::Result<()>
{
    let ws = tempfile::tempdir()?;
    let (engine, seen) = gated_run(ws.path(), &build_file(""), None).await?;

    let notice = &seen.req.notices[0];
    assert_eq!(notice.name, "plan");
    assert_eq!(seen.texts, [Some("push api:prod\n".to_owned())]);
    let approval_dir = engine.home.join("approval");
    assert!(
        !approval_dir.exists(),
        "no notice is written to disk: {:?}",
        std::fs::read_dir(&approval_dir).map(|d| d.flatten().map(|e| e.path()).collect::<Vec<_>>())
    );
    Ok(())
}

/// What an attached viewer does with the sources a session records: read the
/// notice again from the local cache, read-only, by the roots the request
/// names.
#[tokio::test]
async fn a_reader_reads_the_notice_from_the_store() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let (_engine, seen) = gated_run(ws.path(), &build_file(""), None).await?;

    let notice = &seen.req.notices[0];
    assert_eq!(notice.sources.len(), 1, "{:?}", notice.sources);
    assert_eq!(notice.sources[0].addr, "//p:plan");
    assert!(
        matches!(notice.sources[0].origin, NoticeOrigin::Cache { .. }),
        "{:?}",
        notice.sources[0].origin
    );
    let roots = seen.req.roots.clone();
    let sources = notice.sources.clone();
    let read =
        tokio::task::spawn_blocking(move || read_notice_from_store(&roots, &sources)).await?;
    assert_eq!(read.as_deref(), Some("push api:prod\n"));
    Ok(())
}

/// A `cache = False` input keeps its revision only in the run's memory; the
/// gate spills it into the durable store under its own `{hashin}_{nanos}`
/// key before asking, so the notice reads from the store like any other —
/// while the gate is pending, and to another reader after.
///
/// Red before the spill: this was `an_uncached_input_reads_as_unavailable`,
/// asserting `read_notice_from_store(..) == None` for the same input.
#[tokio::test]
async fn a_cache_false_input_is_readable_while_the_gate_is_pending() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let (_engine, seen) = gated_run(ws.path(), &build_file("\n    cache = False,"), None).await?;

    assert_eq!(
        seen.texts,
        [Some("push api:prod\n".to_owned())],
        "the gate's reader reads the spilled revision"
    );
    let notice = &seen.req.notices[0];
    let NoticeOrigin::Cache { revision, .. } = &notice.sources[0].origin else {
        panic!("not a cache origin: {:?}", notice.sources[0].origin);
    };
    assert!(
        revision.contains('_'),
        "an uncached input is spilled under a `{{hashin}}_{{nanos}}` key no lookup hits: {revision}"
    );
    let roots = seen.req.roots.clone();
    let sources = notice.sources.clone();
    let read =
        tokio::task::spawn_blocking(move || read_notice_from_store(&roots, &sources)).await?;
    assert_eq!(read.as_deref(), Some("push api:prod\n"));
    Ok(())
}

/// Past the cap a reader stops reading and ends the text with a line saying
/// how much there was and where to read all of it.
#[tokio::test]
async fn an_over_cap_notice_reads_truncated() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    let (_engine, seen) = gated_run(ws.path(), &build_file(""), Some(4)).await?;

    assert_eq!(
        seen.texts,
        [Some(
            "push\n… notice truncated: 4 of 14 bytes shown; full text: heph inspect outputs //p:plan\n"
                .to_owned()
        )]
    );
    Ok(())
}

/// `//p:push`, whose `deps` are `deps` and whose one notice is `notice`.
/// `//p:both` is a group that names `:plan` and `:diff` itself, and `//p:lib`
/// hands `:diff` down under the name `inherited`.
fn notice_build(deps: &str, notice: &str) -> String {
    format!(
        r#"
target(name = "plan", driver = "bash", run = "echo plan > $OUT", out = "plan.txt")
target(name = "diff", driver = "bash", run = "echo diff > $OUT", out = "diff.txt")
target(name = "both", driver = "group", deps = {{"g1": ":plan", "g2": ":diff"}})
target(
    name = "lib",
    driver = "bash",
    run = "echo lib > $OUT",
    out = "lib.txt",
    transitive = {{"deps": {{"inherited": ":diff"}}}},
)
target(
    name = "push",
    driver = "bash",
    deps = {deps},
    run = "echo pushed > $OUT",
    out = "out.txt",
    approval = {{"required": True, "notice": ["{notice}"]}},
)
"#
    )
}

/// The one dep of a driver's own option goes by the option's name.
#[tokio::test]
async fn a_notice_shows_a_drivers_own_option_by_its_name() -> anyhow::Result<()> {
    let build = r#"
target(name = "plan", driver = "bash", run = "echo plan > $OUT", out = "plan.txt")
target(name = "push", driver = "template", src = ":plan", out = "out.txt", vars = {},
       approval = {"required": True, "notice": ["src"]})
"#;
    let ws = tempfile::tempdir()?;
    let (_engine, seen) = gated_run(ws.path(), build, None).await?;
    assert_eq!(seen.texts, [Some("plan\n".to_owned())]);
    Ok(())
}

/// A notice shows what the target named so, and nothing else: every dep under
/// a name, or every unnamed input of an option.
#[tokio::test]
async fn a_notice_shows_the_inputs_the_target_named_so() -> anyhow::Result<()> {
    for (deps, notice, want) in [
        (r#"{"plan": ":plan", "diff": ":diff"}"#, "diff", "diff\n"),
        (r#"{"deps": ":plan", "x": ":diff"}"#, "deps", "plan\n"),
        // A name is matched whole, whatever it holds.
        (r#"{"a|b": ":plan", "b": ":diff"}"#, "b", "diff\n"),
        (r#"[":plan"]"#, "deps", "plan\n"),
        // A group's members go by the target's name for the group.
        (r#"{"plan": ":both"}"#, "plan", "plan\ndiff\n"),
        (r#"[":both"]"#, "deps", "plan\ndiff\n"),
        (r#"{"plan": ":both|g2"}"#, "plan", "diff\n"),
        // A dep handed down goes by the name it joins.
        (r#"{"x": ":lib"}"#, "inherited", "diff\n"),
    ] {
        let ws = tempfile::tempdir()?;
        let (_engine, seen) = gated_run(ws.path(), &notice_build(deps, notice), None)
            .await
            .with_context(|| format!("deps = {deps}, notice = {notice}"))?;
        assert_eq!(
            seen.texts,
            [Some(want.to_owned())],
            "deps = {deps}, notice = {notice}"
        );
    }
    Ok(())
}

/// A notice the target named nothing by is refused, before anything runs: the
/// driver's own id for the input (`dep|plan`) and its parts are no names.
#[tokio::test]
async fn a_notice_naming_no_input_is_refused() -> anyhow::Result<()> {
    for (deps, notice) in [
        (r#"{"plan": ":plan"}"#, "dep"),
        (r#"{"plan": ":plan"}"#, "0"),
        (r#"{"plan": ":plan"}"#, "dep|plan"),
        (r#"{"plan": ":plan"}"#, "pla"),
        // The option of a named dep is not that dep's name.
        (r#"{"plan": ":plan"}"#, "deps"),
        // An unnamed dep is not named by the empty name.
        (r#"[":plan"]"#, ""),
        // The group's own name for a member is not the target's.
        (r#"{"plan": ":both"}"#, "g1"),
    ] {
        let ws = tempfile::tempdir()?;
        let err = match gated_run(ws.path(), &notice_build(deps, notice), None).await {
            Ok((_, seen)) => panic!(
                "deps = {deps}: notice {notice:?} was accepted, and showed {:?}",
                seen.texts
            ),
            Err(e) => format!("{e:#}"),
        };
        assert!(
            err.contains(&format!("approval notice `{notice}` names no input")),
            "deps = {deps}, notice = {notice}: {err}"
        );
    }
    Ok(())
}

/// Answers every request with `approve`, keeping the addresses that asked.
struct Answering {
    approve: bool,
    asked: Mutex<Vec<String>>,
}

#[async_trait]
impl ApprovalHandler for Answering {
    async fn request_approval(
        &self,
        req: ApprovalRequest,
        _ctoken: &StdCancellationToken,
    ) -> anyhow::Result<bool> {
        self.asked
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(req.addr);
        Ok(self.approve)
    }
}

/// Invoke the entrypoint `//p:dev` as `heph run` does, every approval answered
/// with `approve`. Returns how it ended, what asked, and whether its program
/// ran (it writes the file `$HEPH_TEST_OUT` names).
async fn invoke_dev(
    engine: &Arc<Engine>,
    approve: bool,
) -> anyhow::Result<(anyhow::Result<InvokeOutcome>, Vec<String>, bool)> {
    let handler = answering(approve);
    let (outcome, ran) = invoke_dev_with(engine, Some(handler.clone()), false).await?;
    Ok((outcome, handler.take_asked(), ran))
}

fn answering(approve: bool) -> Arc<Answering> {
    Arc::new(Answering {
        approve,
        asked: Mutex::new(Vec::new()),
    })
}

impl Answering {
    fn take_asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.asked.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

/// [`invoke_dev`] with any handler, or none, and `--shell`.
async fn invoke_dev_with(
    engine: &Arc<Engine>,
    handler: Option<Arc<dyn ApprovalHandler>>,
    shell: bool,
) -> anyhow::Result<(anyhow::Result<InvokeOutcome>, bool)> {
    let caller = tempfile::tempdir()?;
    let out = caller.path().join("ran");
    let rs = engine.new_state_full(
        true,
        None,
        hcore::pending::Pending::new_counter(),
        Engine::DEFAULT_LOG_TAIL_LINES,
        handler,
    );
    let env = vec![
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("HEPH_TEST_OUT".into(), out.as_os_str().to_owned()),
    ];
    let req = InvokeRequest::new(parse_addr("//p:dev")?, caller.path(), env).with_shell(shell);
    let outcome = Arc::clone(engine).invoke(rs, req).await;
    Ok((outcome, out.exists()))
}

/// `outcome` is `//p:dev` refused at its own gate: the type and the words a
/// denied build fails with.
fn assert_denied(what: &str, outcome: anyhow::Result<InvokeOutcome>) {
    let Ok(InvokeOutcome::Failed(e)) = outcome else {
        panic!("{what}: a refused approval must fail the run: {outcome:?}");
    };
    let denied = e.downcast_ref::<ApprovalDeniedError>();
    assert_eq!(
        denied.map(|d| d.addr.format()).as_deref(),
        Some("//p:dev"),
        "{what}: {e:#}"
    );
    assert_eq!(
        format!("{e:#}"),
        "approval //p:dev: approval denied for //p:dev",
        "{what}"
    );
}

fn dev_workspace(build: &str) -> anyhow::Result<(hcore::fsutil::TempDir, Arc<Engine>)> {
    let ws = hcore::fsutil::tempdir()?;
    std::fs::create_dir_all(ws.path().join("p"))?;
    std::fs::write(ws.path().join("p/BUILD"), build)?;
    let engine = engine(ws.path())?;
    Ok((ws, engine))
}

/// `//p:dev`, an entrypoint with a dep it names `plan`, and `approval`.
fn gated_dev(approval: &str) -> String {
    format!(
        r#"
target(name = "plan", driver = "bash", run = "echo plan > $OUT", out = "plan.txt")
target(name = "dev", driver = "bash", entrypoint = True, deps = {{"plan": ":plan"}},
       approval = {approval}, run = 'echo ran > "$HEPH_TEST_OUT"')
"#
    )
}

const SPELLINGS: [&str; 2] = ["True", r#"{"required": True}"#];

/// An entrypoint's own `approval` asks once before each run, in either
/// spelling: nothing is remembered from one run to the next.
#[tokio::test]
async fn an_entrypoint_with_approval_asks_before_every_run() -> anyhow::Result<()> {
    for approval in SPELLINGS {
        let (_ws, engine) = dev_workspace(&gated_dev(approval))?;
        for run in ["first", "second"] {
            let (outcome, asked, ran) = invoke_dev(&engine, true).await?;
            assert!(
                matches!(outcome, Ok(InvokeOutcome::Exited(Exit::Code(0)))),
                "approval = {approval}, {run} run: {outcome:?}"
            );
            assert_eq!(asked, ["//p:dev"], "approval = {approval}, {run} run");
            assert!(ran, "approval = {approval}, {run} run: it did not run");
        }
    }
    Ok(())
}

/// A "no" ends the run before the program starts, as a denied build ends.
#[tokio::test]
async fn a_no_stops_an_entrypoint() -> anyhow::Result<()> {
    for approval in SPELLINGS {
        let (_ws, engine) = dev_workspace(&gated_dev(approval))?;
        let (outcome, asked, ran) = invoke_dev(&engine, false).await?;
        assert_eq!(asked, ["//p:dev"], "approval = {approval}");
        assert!(!ran, "approval = {approval}: the program ran after a no");
        assert_denied(approval, outcome);
    }
    Ok(())
}

/// Nobody to ask is a refusal too, never a run nobody approved.
#[tokio::test]
async fn an_entrypoint_with_approval_and_nobody_to_ask_does_not_run() -> anyhow::Result<()> {
    let (_ws, engine) = dev_workspace(&gated_dev("True"))?;
    let (outcome, ran) = invoke_dev_with(&engine, None, false).await?;
    assert!(!ran, "the program ran unasked");
    let Ok(InvokeOutcome::Failed(e)) = outcome else {
        panic!("nobody to ask must fail the run: {outcome:?}");
    };
    let e = format!("{e:#}");
    assert!(
        e.contains("//p:dev requires approval") && e.contains("--auto-approve"),
        "{e}"
    );
    Ok(())
}

/// The shell opens in the entrypoint's sandbox, with its credentials: it is
/// asked for like a run.
#[tokio::test]
async fn a_shell_into_an_entrypoint_asks() -> anyhow::Result<()> {
    let (_ws, engine) = dev_workspace(&gated_dev("True"))?;
    let handler = answering(false);
    let (outcome, _) = invoke_dev_with(&engine, Some(handler.clone()), true).await?;
    assert_eq!(handler.take_asked(), ["//p:dev"]);
    assert_denied("--shell", outcome);
    Ok(())
}

/// `--prepare` builds the deps and runs nothing, so it asks nothing.
#[tokio::test]
async fn preparing_an_entrypoint_does_not_ask() -> anyhow::Result<()> {
    let (_ws, engine) = dev_workspace(&gated_dev("True"))?;
    let handler = answering(false);
    let rs = engine.new_state_full(
        true,
        None,
        hcore::pending::Pending::new_counter(),
        Engine::DEFAULT_LOG_TAIL_LINES,
        Some(handler.clone()),
    );
    Arc::clone(&engine)
        .prepare_invocation(
            rs,
            PrepareRequest::new(
                parse_addr("//p:dev")?,
                Vec::new(),
                EndpointBinding::default(),
                InvocationId::new("prep")?,
            ),
        )
        .await?;
    assert!(handler.take_asked().is_empty());
    Ok(())
}

/// The notice of an entrypoint is a dep's output, built by the time it asks.
#[tokio::test]
async fn an_entrypoints_notice_shows_its_dep() -> anyhow::Result<()> {
    let (_ws, engine) = dev_workspace(&gated_dev(r#"{"required": True, "notice": ["plan"]}"#))?;
    let handler = Arc::new(Recording {
        cap: None,
        seen: Mutex::new(Vec::new()),
    });
    let (outcome, ran) = invoke_dev_with(&engine, Some(handler.clone()), false).await?;
    assert!(ran, "{outcome:?}");
    let seen = handler.seen.lock().unwrap_or_else(PoisonError::into_inner);
    let [seen] = &seen[..] else {
        panic!("asked {} times", seen.len());
    };
    assert_eq!(seen.req.addr, "//p:dev");
    assert_eq!(seen.req.notices[0].name, "plan");
    assert_eq!(seen.texts, [Some("plan\n".to_owned())]);
    Ok(())
}

/// A notice naming no dep fails with the def, as a build target's does.
#[tokio::test]
async fn an_entrypoints_notice_naming_no_dep_fails_with_the_def() -> anyhow::Result<()> {
    let (_ws, engine) = dev_workspace(&gated_dev(r#"{"required": True, "notice": ["nope"]}"#))?;
    let Err(def) = Arc::clone(&engine)
        .get_def(engine.new_state(), &parse_addr("//p:dev")?)
        .await
    else {
        panic!("the def resolved");
    };
    let def = format!("{def:#}");
    assert!(
        def.contains("approval notice `nope` names no input of //p:dev; it can name `plan`"),
        "{def}"
    );
    Ok(())
}

/// A "no" comes before the run takes anything: its credential, its scratch
/// directory and its sandbox. The "yes" after it takes all three, so the
/// three observations can see one.
#[tokio::test]
async fn a_no_takes_no_credential_scratch_or_sandbox() -> anyhow::Result<()> {
    let ws = crate::common::Workspace::new();
    let marker = ws.dir.path().join("acquired");
    ws.write_build_file(
        "auth",
        &format!(
            r#"target(name = "c", driver = "auth.credential",
       sources = [heph.auth.exec(["sh", "-c", "touch '{}'; printf '{{\"token\":\"tok\"}}'"],
           fields = {{"token": "token"}})],
       present = {{"env": {{"TOKEN": "${{token}}"}}}})"#,
            marker.display()
        ),
    );
    ws.write_build_file(
        "p",
        r#"
target(name = "s", driver = "scratch", env = "MYCACHE")
target(name = "dev", driver = "bash", entrypoint = True, approval = True,
       credentials = ["//auth:c"], scratch = [":s"], workdir = "sandbox",
       run = 'echo "$TOKEN" > "$HEPH_TEST_OUT"')
"#,
    );
    let home = &ws.engine.home;
    let taken = || {
        [
            marker.exists(),
            home.join("scratch").exists(),
            home.join("sandbox/p/__invoke").exists(),
        ]
    };

    let (outcome, asked, ran) = invoke_dev(&ws.engine, false).await?;
    assert_eq!(asked, ["//p:dev"]);
    assert!(!ran);
    assert_denied("no", outcome);
    assert_eq!(taken(), [false; 3], "credential, scratch, sandbox");

    let (outcome, _, ran) = invoke_dev(&ws.engine, true).await?;
    assert!(ran, "{outcome:?}");
    assert_eq!(taken(), [true; 3], "credential, scratch, sandbox");
    Ok(())
}

/// `approval` that asks for nothing is no declaration of it.
#[tokio::test]
async fn an_entrypoint_that_requires_no_approval_runs() -> anyhow::Result<()> {
    for approval in ["False", r#"{"required": False}"#] {
        let (_ws, engine) = dev_workspace(&format!(
            r#"
target(name = "dev", driver = "bash", entrypoint = True, approval = {approval},
       run = 'echo ran > "$HEPH_TEST_OUT"')
"#
        ))?;
        let (outcome, asked, ran) = invoke_dev(&engine, false).await?;
        assert!(
            matches!(outcome, Ok(InvokeOutcome::Exited(Exit::Code(0)))),
            "approval = {approval}: {outcome:?}"
        );
        assert!(ran, "approval = {approval}: the program did not run");
        assert!(asked.is_empty(), "approval = {approval}: {asked:?}");
    }
    Ok(())
}

/// A gated dep with `cache = False` asks before every run of an entrypoint
/// that has no `approval` of its own, and a "no" stops the run before the
/// program starts.
#[tokio::test]
async fn a_gated_dep_asks_before_every_run_of_an_entrypoint() -> anyhow::Result<()> {
    let (_ws, engine) = dev_workspace(
        r#"
target(name = "confirm", driver = "bash", run = "true", cache = False, approval = True)
target(name = "dev", driver = "bash", entrypoint = True, deps = [":confirm"],
       run = 'echo ran > "$HEPH_TEST_OUT"')
"#,
    )?;
    for run in ["first", "second"] {
        let (outcome, asked, ran) = invoke_dev(&engine, true).await?;
        assert!(
            matches!(outcome, Ok(InvokeOutcome::Exited(Exit::Code(0)))),
            "{run} run: {outcome:?}"
        );
        assert_eq!(asked, ["//p:confirm"], "{run} run");
        assert!(ran, "{run} run: the program did not run");
    }

    let (outcome, asked, ran) = invoke_dev(&engine, false).await?;
    assert_eq!(asked, ["//p:confirm"]);
    assert!(!ran, "the program ran after a refused approval");
    let Ok(InvokeOutcome::Failed(e)) = outcome else {
        panic!("a refused approval must fail the run: {outcome:?}");
    };
    assert!(
        format!("{e:#}").contains("//p:confirm"),
        "names what was refused: {e:#}"
    );
    Ok(())
}

/// A notice whose input is a workspace source file is read in place, from the
/// workspace root — never copied into a cache — and only while the file still
/// hashes to what the gate saw.
#[tokio::test]
async fn a_source_file_notice_reads_from_the_workspace() -> anyhow::Result<()> {
    let ws = tempfile::tempdir()?;
    std::fs::create_dir_all(ws.path().join("p"))?;
    std::fs::write(ws.path().join("p/TERMS"), "terms v1\n")?;
    let build = r#"
target(
    name = "push",
    driver = "bash",
    deps = {"terms": "//@heph/fs:file@f=p/TERMS"},
    run = "echo pushed > $OUT",
    out = "out.txt",
    approval = {"required": True, "notice": ["terms"]},
)
"#;
    let (_engine, seen) = gated_run(ws.path(), build, None).await?;

    assert_eq!(seen.texts, [Some("terms v1\n".to_owned())]);
    let notice = &seen.req.notices[0];
    assert_eq!(notice.sources.len(), 1, "{:?}", notice.sources);
    let NoticeOrigin::File { path, .. } = &notice.sources[0].origin else {
        panic!("not a file origin: {:?}", notice.sources[0].origin);
    };
    assert_eq!(path, "p/TERMS", "recorded relative to the workspace root");

    // The file changed since the gate: what a reader would show is no
    // longer what was approved, so it reads as unavailable.
    std::fs::write(ws.path().join("p/TERMS"), "terms v2\n")?;
    let roots = seen.req.roots.clone();
    let sources = notice.sources.clone();
    let read =
        tokio::task::spawn_blocking(move || read_notice_from_store(&roots, &sources)).await?;
    assert_eq!(read, None, "a changed source file reads as unavailable");
    Ok(())
}
