#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common;

use common::Workspace;

#[tokio::test]
async fn test_bash_stdout_no_artifacts() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "hello",
        r#"target(name = "greet", driver = "bash", run = "printf 'hi there'")"#,
    );

    let result = ws.run("//hello:greet").await?;
    assert!(
        result.artifacts.is_empty(),
        "stdout-only target should produce no artifacts"
    );
    Ok(())
}

#[tokio::test]
async fn test_bash_out_file_artifact() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "out",
        r#"target(name = "gen", driver = "bash", run = "printf 'generated' > $OUT", out = "result.txt")"#,
    );

    let result = ws.run("//out:gen").await?;
    assert!(!result.artifacts.is_empty(), "no artifacts produced");

    let paths = common::artifact_paths(&result);
    assert!(
        paths.iter().any(|p| p.ends_with("result.txt")),
        "result.txt not found in artifacts: {paths:?}"
    );

    let content = common::artifact_string(&result);
    assert!(content.contains("generated"), "got: {content:?}");
    Ok(())
}

#[tokio::test]
async fn test_target_not_found() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let err = ws.run("//nonexistent:target").await;
    assert!(err.is_err(), "expected error for missing target");
    Ok(())
}

#[tokio::test]
async fn test_two_targets_same_package() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "multi",
        r#"
target(name = "a", driver = "bash", run = "printf 'AAA' > $OUT", out = "a.txt")
target(name = "b", driver = "bash", run = "printf 'BBB' > $OUT", out = "b.txt")
"#,
    );

    // Read each artifact immediately — the engine writes all tars to a shared temp path
    // so content must be consumed before the next target overwrites it.
    let a = ws.run("//multi:a").await?;
    let a_content = common::artifact_string(&a);

    let b = ws.run("//multi:b").await?;
    let b_content = common::artifact_string(&b);

    assert!(a_content.contains("AAA"), "a: {a_content:?}");
    assert!(b_content.contains("BBB"), "b: {b_content:?}");
    Ok(())
}

#[tokio::test]
async fn test_cached_run() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "cached",
        r#"target(name = "t", driver = "bash", run = "printf 'cached_ok' > $OUT", out = "out.txt")"#,
    );

    let r1 = ws.run("//cached:t").await?;
    let r2 = ws.run("//cached:t").await?;

    assert!(common::artifact_string(&r1).contains("cached_ok"));
    assert!(common::artifact_string(&r2).contains("cached_ok"));
    Ok(())
}

#[tokio::test]
async fn test_force_run() -> anyhow::Result<()> {
    use heph::engine::{OutputMatcher, ResultOptions};
    use heph::htaddr::parse_addr;

    let ws = Workspace::new();
    ws.write_build_file(
        "force",
        r#"target(name = "t", driver = "bash", run = "printf 'forced' > $OUT", out = "out.txt")"#,
    );

    let addr = parse_addr("//force:t")?;
    let e = ws.engine.clone();
    let rs = e.clone().new_state();
    let result = e
        .result_addr(
            rs,
            &addr,
            OutputMatcher::All,
            &ResultOptions {
                force: true,
                ..Default::default()
            },
        )
        .await?;

    assert!(common::artifact_string(&result).contains("forced"));
    Ok(())
}

#[tokio::test]
async fn test_failing_command_returns_error() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "fail",
        r#"target(name = "t", driver = "bash", run = "exit 1")"#,
    );

    let err = ws.run("//fail:t").await;
    assert!(err.is_err(), "expected error from failing command");
    Ok(())
}

#[tokio::test]
async fn test_failure_surfaces_process_log_tail() -> anyhow::Result<()> {
    // The failure diagnostic reads the last log lines from the failure slot's
    // copy of the log (the failed target's sandbox is removed once the slot is
    // filled), so the captured output must reach the recorded failure
    // end-to-end.
    let ws = Workspace::new();
    ws.write_build_file(
        "fail",
        r#"target(name = "t", driver = "bash", run = "echo distinctive-marker-line; exit 3")"#,
    );

    let err = match ws.run("//fail:t").await {
        Ok(_) => panic!("expected error from failing command"),
        Err(e) => e,
    };
    let msg = format!("{err:#}");
    assert!(
        msg.contains("distinctive-marker-line"),
        "log tail must surface the process output, got: {msg}"
    );
    Ok(())
}

#[tokio::test]
async fn test_output_selection_filters_to_named_output() -> anyhow::Result<()> {
    // `heph run --output foo` resolves only the requested output group; the
    // sibling output's artifact must not surface. Mirrors the OutputMatcher::Exact
    // path the CLI takes.
    let ws = Workspace::new();
    ws.write_build_file(
        "sel",
        r#"
target(
    name = "t",
    driver = "bash",
    run = "printf 'FOO' > $OUT_FOO; printf 'BAR' > $OUT_BAR",
    out = {"foo": ["foo.txt"], "bar": ["bar.txt"]},
)
"#,
    );

    let only_foo = ws.run_addr_outputs("//sel:t", &["foo"]).await?;
    let paths = common::artifact_paths(&only_foo);
    assert!(
        paths.iter().any(|p| p.ends_with("foo.txt")),
        "foo.txt must be present: {paths:?}"
    );
    assert!(
        !paths.iter().any(|p| p.ends_with("bar.txt")),
        "bar.txt must be filtered out: {paths:?}"
    );
    Ok(())
}

#[tokio::test]
async fn test_output_selection_unknown_name_errors() -> anyhow::Result<()> {
    // An output name the target does not declare must fail loudly, not silently
    // resolve to an empty set.
    let ws = Workspace::new();
    ws.write_build_file(
        "selerr",
        r#"target(name = "t", driver = "bash", run = "printf 'X' > $OUT", out = "x.txt")"#,
    );

    let err = match ws.run_addr_outputs("//selerr:t", &["nope"]).await {
        Ok(_) => panic!("unknown output must error"),
        Err(e) => e,
    };
    let msg = format!("{err:#}");
    assert!(msg.contains("output not found"), "got: {msg}");
    Ok(())
}

/// A command that is still running must not stop another from rebuilding.
///
/// A request keeps a riding read on every target whose artifacts it still
/// uses, and a long-running `heph run` uses them as long as its process lives. The read used to cover the whole addr, so a second `heph` needing a
/// *new* revision of one of those targets — an input changed in between —
/// parked behind it until the first command exited, reporting
/// `(locked, holder unknown)`. Readers now hold only the revision they read.
///
/// Two engines over one root are two `heph` processes as far as the `flock`
/// backend is concerned: the kernel arbitrates per open file description.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_command_does_not_block_a_rebuild_of_a_new_revision() -> anyhow::Result<()> {
    use heph::engine::{OutputMatcher, ResultOptions};
    use heph::htaddr::parse_addr;

    let ws = Workspace::new();
    let addr = parse_addr("//held:t")?;
    let build = |v: &str| {
        format!(
            r#"target(name = "t", driver = "bash", run = "printf '{v}' > $OUT", out = "out.txt")"#
        )
    };

    ws.write_build_file("held", &build("v1"));
    let running = ws.reopen()?;
    let running_rs = running.new_state();
    let held = running
        .clone()
        .result_addr(
            running_rs.clone(),
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    assert_eq!(common::artifact_string(&held), "v1");

    ws.write_build_file("held", &build("v2"));
    let other = ws.reopen()?;
    let other_rs = other.new_state();
    let rebuilt = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        other.clone().result_addr(
            other_rs.clone(),
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        ),
    )
    .await
    .expect("the rebuild waited on the running command's read of the old revision")?;
    assert_eq!(common::artifact_string(&rebuilt), "v2");

    // The running command's artifacts are untouched by the other's build.
    assert_eq!(common::artifact_string(&held), "v1");
    drop((rebuilt, other_rs, held, running_rs));
    Ok(())
}

/// A read lock lasts as long as the artifacts are in use — not as long as the
/// request, and so not as long as the process.
///
/// An LSP or a daemon keeps a request (or the engine) alive indefinitely. If
/// the per-request memoizers kept a resolved target's read lock, every target
/// it ever resolved would stay locked machine-wide: no `--force` rebuild, no
/// GC, from any other `heph`. Here the first engine resolves a target, drops
/// the result but keeps the request, and a second engine force-rebuilds that
/// very revision — which needs every reader of it gone.
///
/// And the request still works afterwards: resolving the target again in the
/// same request re-acquires the read rather than relying on one it let go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_request_holds_no_lock_on_results_it_no_longer_uses() -> anyhow::Result<()> {
    use heph::engine::{OutputMatcher, ResultOptions};
    use heph::htaddr::parse_addr;

    let ws = Workspace::new();
    let addr = parse_addr("//idle:t")?;
    ws.write_build_file(
        "idle",
        r#"target(name = "t", driver = "bash", run = "printf 'v' > $OUT", out = "out.txt")"#,
    );

    let resident = ws.reopen()?;
    let resident_rs = resident.new_state();
    let first = resident
        .clone()
        .result_addr(
            resident_rs.clone(),
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    drop(first);

    let other = ws.reopen()?;
    let forced = ResultOptions {
        force: true,
        ..ResultOptions::default()
    };
    let rebuilt = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        other
            .clone()
            .result_addr(other.new_state(), &addr, OutputMatcher::All, &forced),
    )
    .await
    .expect("the forced rebuild waited on a read lock the live request no longer uses")?;
    assert_eq!(common::artifact_string(&rebuilt), "v");
    drop(rebuilt);

    let again = resident
        .clone()
        .result_addr(
            resident_rs.clone(),
            &addr,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await?;
    assert_eq!(common::artifact_string(&again), "v");
    Ok(())
}

/// Whether `e` is a revision that changed under a lapsed read: on its chain,
/// or as the typed fact of the failure the request recorded (whose chain is
/// not kept), and said once, without the address repeated.
fn is_revision_changed(e: &anyhow::Error, addr: &heph::htaddr::Addr) -> bool {
    let typed = e.chain().any(|c| {
        c.is::<heph::engine::error::RevisionChangedError>()
            || c.downcast_ref::<heph::engine::error::TargetFailure>()
                .is_some_and(|tf| tf.revision_changed.is_some())
    });
    let addr = addr.format();
    typed && !format!("{e:#}").contains(&format!("{addr}: {addr}:"))
}

/// Resolve `addr`'s outputs in `rs`, as a request coming back to a target it
/// already resolved does.
async fn resolve_all(
    engine: &std::sync::Arc<heph::engine::Engine>,
    rs: &std::sync::Arc<heph::engine::request_state::RequestState>,
    addr: &heph::htaddr::Addr,
    opts: &heph::engine::ResultOptions,
) -> anyhow::Result<std::sync::Arc<heph::engine::EResult>> {
    engine
        .clone()
        .result_addr(rs.clone(), addr, heph::engine::OutputMatcher::All, opts)
        .await
}

/// A request that comes back to a revision after its read lapsed must not hand
/// out what it memoized if another `heph` `clean`ed that revision in between:
/// the blobs those artifacts point at are gone. It re-acquires the read, finds
/// the manifest missing, and fails with the typed error — never an IO error
/// on a dangling blob.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revision_cleaned_while_unused_is_not_served_from_the_request() -> anyhow::Result<()> {
    use heph::engine::ResultOptions;
    use heph::htaddr::parse_addr;

    let ws = Workspace::new();
    let addr = parse_addr("//gone:t")?;
    ws.write_build_file(
        "gone",
        r#"target(name = "t", driver = "bash", run = "printf 'v' > $OUT", out = "out.txt")"#,
    );

    let resident = ws.reopen()?;
    let rs = resident.new_state();
    let opts = ResultOptions::default();
    drop(resolve_all(&resident, &rs, &addr, &opts).await?);

    let other = ws.reopen()?;
    let stats = other
        .clone()
        .clean(
            other.new_state(),
            &heph::htmatcher::Matcher::Addr(addr.clone()),
            heph::engine::Discovery::Complete,
        )
        .await?;
    assert!(
        stats.revisions_removed > 0,
        "the clean removed nothing: {stats:?}"
    );

    let err = match resolve_all(&resident, &rs, &addr, &opts).await {
        Ok(r) => panic!(
            "served memoized artifacts of a cleaned revision: {:?}",
            common::artifact_paths(&r)
        ),
        Err(e) => e,
    };
    assert!(is_revision_changed(&err, &addr), "got: {err:#}");
    Ok(())
}

/// Cleaned, then rebuilt to the same bytes, by another `heph`: the rebuild
/// stored them under new names and the ones this request resolved are gone. The
/// outputs are the same, so the request reads the rebuilt blobs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revision_cleaned_and_rebuilt_alike_while_unused_is_served() -> anyhow::Result<()> {
    use heph::engine::ResultOptions;
    use heph::htaddr::parse_addr;

    let ws = Workspace::new();
    let addr = parse_addr("//same:t")?;
    ws.write_build_file(
        "same",
        r#"target(name = "t", driver = "bash", run = "printf 'v' > $OUT", out = "out.txt")"#,
    );
    let opts = ResultOptions::default();

    // One request that built the revision, and one that hit it.
    let builder = ws.reopen()?;
    let builder_rs = builder.new_state();
    drop(resolve_all(&builder, &builder_rs, &addr, &opts).await?);
    let reader = ws.reopen()?;
    let reader_rs = reader.new_state();
    drop(resolve_all(&reader, &reader_rs, &addr, &opts).await?);

    let other = ws.reopen()?;
    let stats = other
        .clone()
        .clean(
            other.new_state(),
            &heph::htmatcher::Matcher::Addr(addr.clone()),
            heph::engine::Discovery::Complete,
        )
        .await?;
    assert_eq!(stats.revisions_removed, 1, "{stats:?}");
    drop(resolve_all(&other, &other.new_state(), &addr, &opts).await?);

    for (engine, rs) in [(&builder, &builder_rs), (&reader, &reader_rs)] {
        let again = resolve_all(engine, rs, &addr, &opts).await?;
        assert_eq!(common::artifact_string(&again), "v");
        // A second reader joins the read the first still holds.
        let joined = resolve_all(engine, rs, &addr, &opts).await?;
        assert_eq!(common::artifact_string(&joined), "v");
    }
    Ok(())
}

/// The same for a non-reproducible target `--force`-rebuilt by another `heph`
/// while the request was not using it: the key holds other outputs now.
/// Serving them under the hashout this request already handed out would be a
/// silently wrong build. It gets its own bytes while they are there, and an
/// error once they are not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_revision_rebuilt_differently_while_unused_is_not_served() -> anyhow::Result<()> {
    use heph::engine::ResultOptions;
    use heph::htaddr::parse_addr;

    let ws = Workspace::new();
    let addr = parse_addr("//flaky:t")?;
    ws.write_build_file(
        "flaky",
        r#"target(name = "t", driver = "bash", run = "printf '%s-%s' $$ $RANDOM$RANDOM > $OUT", out = "out.txt")"#,
    );

    let resident = ws.reopen()?;
    let rs = resident.new_state();
    let opts = ResultOptions::default();
    let first = resolve_all(&resident, &rs, &addr, &opts).await?;
    let first_bytes = common::artifact_string(&first);
    drop(first);

    let other = ws.reopen()?;
    let forced = ResultOptions {
        force: true,
        ..ResultOptions::default()
    };
    // The sqlite cache commits through a write-behind queue. Hold `other`'s
    // writes there: the window a slow writer thread used to open by chance
    // (once in CI, on linux/amd64), held open on purpose. A forced build that
    // returned now would have released its lock on a revision no other engine
    // can see yet, and `resident` would revalidate against the old manifest.
    let hold = other.hold_local_cache_writes();
    let mut build = tokio::spawn({
        let (other, addr) = (std::sync::Arc::clone(&other), addr.clone());
        async move { resolve_all(&other, &other.new_state(), &addr, &forced).await }
    });
    if let Ok(joined) =
        tokio::time::timeout(std::time::Duration::from_millis(500), &mut build).await
    {
        panic!(
            "the forced build returned, and released its lock, before its revision was \
             committed: {:?}",
            joined.map(|r| r.map(|e| common::artifact_paths(&e)))
        );
    }
    drop(hold);
    let rebuilt = build.await??;
    let rebuilt_bytes = common::artifact_string(&rebuilt);
    assert_ne!(
        rebuilt_bytes, first_bytes,
        "the target must not be reproducible for this test to mean anything"
    );

    // The rebuild wrote beside what this request resolved, so it still reads
    // its own bytes. `rebuilt` is held meanwhile: nothing resolves between this
    // request's two resolutions, so the forced run's cleanup may delete the
    // replaced blobs there, but not from a revision that is being read.
    let again = resolve_all(&resident, &rs, &addr, &opts).await?;
    assert_eq!(common::artifact_string(&again), first_bytes);
    drop(again);
    drop(rebuilt);

    // Deleted, they are gone, and what is built there next is not them.
    let stats = other
        .clone()
        .clean(
            other.new_state(),
            &heph::htmatcher::Matcher::Addr(addr.clone()),
            heph::engine::Discovery::Complete,
        )
        .await?;
    assert_eq!(stats.revisions_removed, 1, "{stats:?}");
    drop(resolve_all(&other, &other.new_state(), &addr, &opts).await?);
    // Its own bytes may still be in this process's memory tier.
    match resolve_all(&resident, &rs, &addr, &opts).await {
        Ok(r) => assert_eq!(common::artifact_string(&r), first_bytes),
        Err(err) => assert!(is_revision_changed(&err, &addr), "got: {err:#}"),
    }
    Ok(())
}

/// Revalidation compares hashouts, not timestamps: a reproducible rebuild by
/// another `heph` wrote the same bytes, so a request coming back to a revision
/// it first resolved as a cache *hit* is still served. (The executed case is
/// `a_live_request_holds_no_lock_on_results_it_no_longer_uses`.)
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_reproducible_rebuild_while_unused_still_serves_the_request() -> anyhow::Result<()> {
    use heph::engine::ResultOptions;
    use heph::htaddr::parse_addr;

    let ws = Workspace::new();
    let addr = parse_addr("//same:t")?;
    ws.write_build_file(
        "same",
        r#"target(name = "t", driver = "bash", run = "printf 'same' > $OUT", out = "out.txt")"#,
    );
    let opts = ResultOptions::default();
    let warm = ws.reopen()?;
    drop(resolve_all(&warm, &warm.new_state(), &addr, &opts).await?);

    let resident = ws.reopen()?;
    let rs = resident.new_state();
    drop(resolve_all(&resident, &rs, &addr, &opts).await?);

    let other = ws.reopen()?;
    let forced = ResultOptions {
        force: true,
        ..ResultOptions::default()
    };
    drop(resolve_all(&other, &other.new_state(), &addr, &forced).await?);

    let again = resolve_all(&resident, &rs, &addr, &opts).await?;
    assert_eq!(common::artifact_string(&again), "same");
    Ok(())
}

/// A meta edge — a dependent folding this target's hashout into its own key —
/// reads no bytes, so it takes no lock at all: not when it first resolves the
/// target, and not when the request comes back to it. Observed by another
/// `heph` holding the revision's write lock: the resolution still answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_hashout_only_resolution_takes_no_lock() -> anyhow::Result<()> {
    use heph::engine::{OutputMatcher, ResultOptions};
    use heph::htaddr::parse_addr;

    let ws = Workspace::new();
    let addr = parse_addr("//meta:t")?;
    ws.write_build_file(
        "meta",
        r#"target(name = "t", driver = "bash", run = "printf 'm' > $OUT", out = "out.txt")"#,
    );

    let resident = ws.reopen()?;
    let rs = resident.new_state();
    let opts = ResultOptions::default();
    let first = resident
        .clone()
        .result_addr(rs.clone(), &addr, OutputMatcher::None, &opts)
        .await?;
    assert!(first.artifacts.is_empty());
    assert_eq!(first.artifacts_meta.len(), 1);
    let hashin = resident.clone().meta(rs.clone(), &addr).await?.hashin;

    let other = ws.reopen()?;
    let other_rs = other.new_state();
    let locks = other.result_lock();
    let target = locks.lock_target(&addr, other_rs.ctoken()).await?;
    let write = locks
        .try_write_revision(&target, &addr, &hashin)?
        .expect("a hashout-only result kept a read on the revision");

    let again = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        resident
            .clone()
            .result_addr(rs.clone(), &addr, OutputMatcher::None, &opts),
    )
    .await
    .expect("a hashout-only resolution waited on the revision's lock")?;
    assert_eq!(
        again.artifacts_meta[0].hashout,
        first.artifacts_meta[0].hashout
    );
    drop((write, first, again));
    Ok(())
}

/// `cache.history` must be enforced *by the run that broke the budget*, not
/// left for the next `heph gc`.
///
/// Three runs of one target, each with a different script, write three cache
/// revisions; the default history budget is 1, so by the end of the third run
/// the two older revisions owe us their disk back. Observed through `gc_all`:
/// a post-run sweep that still finds revisions to reclaim is proof the in-run
/// trim never happened.
///
/// Each run gets a fresh engine over the same root — the next `heph run`'s view
/// of the same on-disk cache. That is not incidental: an in-process re-run
/// replays the memoized spec, so the rewritten BUILD file would produce the
/// same `hashin` and no second revision, and the test could not fail.
///
/// The run is driven through `result_addr` rather than `Workspace::run` so the
/// test owns the two things that decide the outcome, exactly as `heph run`
/// does: the result is released before the request state, and the run is not
/// over until the background queue drains.
#[tokio::test]
async fn cache_history_is_enforced_by_the_end_of_the_run() -> anyhow::Result<()> {
    use heph::engine::{Engine, OutputMatcher, ResultOptions};
    use heph::htaddr::parse_addr;
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    let ws = Workspace::new();
    let addr = parse_addr("//hist:t")?;

    for v in ["v1", "vv22", "vvv333"] {
        // A different script is a different def hash, hence a different
        // `hashin` — a genuinely new revision rather than a re-hit.
        ws.write_build_file(
            "hist",
            &format!(
                r#"target(name = "t", driver = "bash", run = "printf '{v}' > $OUT", out = "out.txt")"#
            ),
        );

        let engine = ws.reopen()?;
        let bg = hcore::pending::Pending::new_counter();
        let rs = engine.new_state_full(
            true,
            None,
            Arc::clone(&bg),
            Engine::DEFAULT_LOG_TAIL_LINES,
            None,
        );
        let result = engine
            .clone()
            .result_addr(
                rs.clone(),
                &addr,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await?;
        // Precondition: each run really did rebuild. If this ever reports a
        // stale value the runs are sharing a revision and the assertions below
        // become vacuous.
        assert_eq!(
            common::artifact_string(&result),
            v,
            "each run must produce its own revision"
        );
        // Release the artifacts, then the request — the order `heph run`'s
        // locals unwind in, and the order that frees the addr's riding read.
        drop(result);
        drop(rs);

        // `bg` is the counter the CLI blocks on before exiting; the run's
        // background cache work is not finished until it reads zero.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        while bg.load(Ordering::Acquire) > 0 {
            assert!(
                std::time::Instant::now() < deadline,
                "background work never drained"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        drop(engine);

        // Assert per run, not once at the end. A single check after the last run
        // cannot tell "every run enforced its budget" from "only the last one
        // did" — run 3's trim protects its own revision and deletes both older
        // ones, so an end-only assertion passes even when two of the three trims
        // silently lost their lock.
        //
        // `gc_all` is the oracle because it reports what a sweep still finds to
        // reclaim; anything above zero is a trim that did not happen. It is also
        // destructive, which is what makes it a *tight* check — it leaves the
        // cache in the state the trim should already have produced, so the next
        // iteration starts clean and any failure is attributable to one run.
        let sweeper = ws.reopen()?;
        let stats = sweeper.clone().gc_all(sweeper.new_state()).await?;
        assert_eq!(
            stats.revisions_removed, 0,
            "after the `{v}` run a sweep still found revisions to reclaim, so \
             that run's post-write trim never ran: {stats:?}"
        );
        assert_eq!(
            stats.revisions_kept, 1,
            "exactly the newest revision survives the `{v}` run: {stats:?}"
        );
    }
    Ok(())
}

/// A pipeline whose *producer* fails must fail the target. Without `-o
/// pipefail` the status is the last stage's — `cat`'s 0 — so the run
/// "succeeds" and the engine caches a revision for a build that failed. This
/// is why the shell drivers are `bash` and not POSIX `sh`, which has no
/// portable pipefail (dash rejects the option outright).
#[tokio::test]
async fn pipeline_producer_failure_fails_the_target() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file(
        "pipe",
        r#"target(name = "t", driver = "bash", run = "echo before\n(echo x; exit 1) | cat")"#,
    );
    let r = ws.run("//pipe:t").await;
    assert!(
        r.is_err(),
        "a failing pipeline producer must fail the target"
    );
    Ok(())
}

/// `driver = "sh"` is gone: a target naming it must fail to resolve, not
/// silently fall back to another shell.
#[tokio::test]
async fn sh_driver_no_longer_exists() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("gone", r#"target(name = "t", driver = "sh", run = "true")"#);
    let err = match ws.run("//gone:t").await {
        Ok(_) => panic!("expected `sh` to be an unknown driver"),
        Err(e) => format!("{e:#}"),
    };
    assert!(
        err.contains("driver not found: sh"),
        "error must name the missing driver, got: {err}"
    );
    Ok(())
}
