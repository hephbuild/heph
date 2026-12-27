#![expect(
    clippy::panic_in_result_fn,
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
use heph::engine::{Config, Engine, InvokeOutcome, InvokeRequest, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use heph::{pluginbuildfile, pluginexec};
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
    let caller = tempfile::tempdir()?;
    let out = caller.path().join("ran");
    let handler = Arc::new(Answering {
        approve,
        asked: Mutex::new(Vec::new()),
    });
    let rs = engine.new_state_full(
        true,
        None,
        hcore::pending::Pending::new_counter(),
        Engine::DEFAULT_LOG_TAIL_LINES,
        Some(handler.clone()),
    );
    let env = vec![
        ("PATH".into(), "/usr/bin:/bin".into()),
        ("HEPH_TEST_OUT".into(), out.as_os_str().to_owned()),
    ];
    let req = InvokeRequest::new(parse_addr("//p:dev")?, caller.path(), env);
    let outcome = Arc::clone(engine).invoke(rs, req).await;
    let asked = std::mem::take(&mut *handler.asked.lock().unwrap_or_else(PoisonError::into_inner));
    Ok((outcome, asked, out.exists()))
}

fn dev_workspace(build: &str) -> anyhow::Result<(hcore::fsutil::TempDir, Arc<Engine>)> {
    let ws = hcore::fsutil::tempdir()?;
    std::fs::create_dir_all(ws.path().join("p"))?;
    std::fs::write(ws.path().join("p/BUILD"), build)?;
    let engine = engine(ws.path())?;
    Ok((ws, engine))
}

/// An entrypoint's run never reaches the gate, so one that declares `approval`
/// is refused with its def, in either spelling: before, it ran unasked.
#[tokio::test]
async fn approval_on_an_entrypoint_is_refused() -> anyhow::Result<()> {
    for approval in [
        "True",
        r#"{"required": True}"#,
        r#"{"required": True, "notice": ["plan"]}"#,
        // The notice is not the mistake to report.
        r#"{"required": True, "notice": ["nope"]}"#,
    ] {
        let (_ws, engine) = dev_workspace(&format!(
            r#"
target(name = "plan", driver = "bash", run = "echo plan > $OUT", out = "plan.txt")
target(name = "dev", driver = "bash", entrypoint = True, deps = {{"plan": ":plan"}},
       approval = {approval}, run = 'echo ran > "$HEPH_TEST_OUT"')
"#
        ))?;
        let (outcome, asked, ran) = invoke_dev(&engine, true).await?;
        assert!(
            !ran,
            "approval = {approval}: the program ran, and what asked first was {asked:?}"
        );
        let err = match outcome {
            Err(e) => format!("{e:#}"),
            Ok(outcome) => panic!("approval = {approval}: not refused with the def: {outcome:?}"),
        };
        assert!(
            err.contains("`approval` is not accepted on //p:dev, an entrypoint"),
            "approval = {approval}: {err}"
        );

        // The def itself is refused: what validating or inspecting reads.
        let Err(def) = Arc::clone(&engine)
            .get_def(engine.new_state(), &parse_addr("//p:dev")?)
            .await
        else {
            panic!("approval = {approval}: the def resolved");
        };
        let def = format!("{def:#}");
        assert!(
            def.contains("`approval` is not accepted on //p:dev, an entrypoint"),
            "approval = {approval}: {def}"
        );

        // Its neighbours in the file are not.
        Arc::clone(&engine)
            .result_addr(
                engine.new_state(),
                &parse_addr("//p:plan")?,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .with_context(|| format!("approval = {approval}: //p:plan"))?;
    }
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

/// What the refusal says to do instead works: a gated dep with `cache = False`
/// asks before every run of the entrypoint, and a "no" stops the run before
/// the program starts.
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
