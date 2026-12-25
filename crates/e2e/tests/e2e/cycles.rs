//! Dependency cycles (error-reporting D8, GRAPH-05/06/07): every entry point
//! that walks the graph detects a cycle instead of waiting on itself, and the
//! error names the whole cycle.
#![expect(
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::{self, Workspace};
use anyhow::Context as _;
use hcore::hmemoizer::downcast_chain_ref;
use heph::engine::fault_provider::{FaultProvider, Faults, GetLog};
use heph::engine::{Engine, OutputMatcher, ResultOptions};
use heph::htaddr::{Addr, parse_addr};
use heph::htmatcher::Matcher;
use heph::pluginstatictarget::Target;
use hplugin::error::{CycleError, TargetFailure};
use htestkit::WorkspaceBuilder;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Semaphore;

fn addr(a: &str) -> Addr {
    parse_addr(a).unwrap_or_else(|e| panic!("parse {a}: {e:#}"))
}

/// `cyc/BUILD`: `self` depends on itself, `p ↔ q`, `w → x → y → z → w`.
fn cyc_ws() -> Workspace {
    let ws = Workspace::new();
    let t = |name: &str, dep: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", run = "echo ok > $OUT", out = "o.txt", deps = [":{dep}"])"#
        )
    };
    let build = [
        t("self", "self"),
        t("p", "q"),
        t("q", "p"),
        t("w", "x"),
        t("x", "y"),
        t("y", "z"),
        t("z", "w"),
    ]
    .join("\n");
    ws.write_build_file("cyc", &build);
    ws
}

/// `heph inspect hashin <a>`: `meta` on a fresh request, which must fail
/// with a [`CycleError`] well within 5 s rather than wait on itself.
async fn hashin_errors_with_cycle(a: &str) -> CycleError {
    let ws = cyc_ws();
    let res = tokio::time::timeout(
        Duration::from_secs(5),
        std::sync::Arc::clone(&ws.engine).meta(ws.engine.new_state(), &addr(a)),
    )
    .await
    .unwrap_or_else(|_| panic!("`inspect hashin {a}` hung on its own cycle"));
    let Err(e) = res else {
        panic!("`inspect hashin {a}` must fail on a cycle");
    };
    downcast_chain_ref::<CycleError>(&e)
        .unwrap_or_else(|| panic!("a CycleError, got: {e:#}"))
        .clone()
}

fn path_of(c: &CycleError) -> Vec<String> {
    c.path.iter().map(Addr::format).collect()
}

/// GRAPH-06, a 1-cycle.
#[tokio::test]
async fn hashin_on_1_cycle_errors() {
    let c = hashin_errors_with_cycle("//cyc:self").await;
    assert_eq!(path_of(&c), ["//cyc:self", "//cyc:self"]);
}

/// GRAPH-06, a 2-cycle.
#[tokio::test]
async fn hashin_on_2_cycle_errors() {
    let c = hashin_errors_with_cycle("//cyc:p").await;
    assert_eq!(path_of(&c), ["//cyc:p", "//cyc:q", "//cyc:p"]);
}

/// GRAPH-06, a 4-cycle.
#[tokio::test]
async fn hashin_on_4_cycle_errors() {
    let c = hashin_errors_with_cycle("//cyc:w").await;
    assert_eq!(
        path_of(&c),
        ["//cyc:w", "//cyc:x", "//cyc:y", "//cyc:z", "//cyc:w"]
    );
}

/// `heph run <a>` with keep-going: its error and every failure it recorded.
async fn run(ws: &Workspace, a: &str) -> (anyhow::Error, Vec<Arc<TargetFailure>>) {
    let rs = ws.engine.new_state_with_fail_fast(false);
    let res = Arc::clone(&ws.engine)
        .result(
            rs.clone(),
            &Matcher::Addr(addr(a)),
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await;
    let err = match res {
        Ok(batch) => batch.errors.into_iter().next().map(|(_, e)| e),
        Err(e) => Some(e),
    }
    .unwrap_or_else(|| panic!("{a} must fail"));
    (err, rs.take_failures())
}

/// A cycle through `runtime_deps` alone is refused before the build takes any
/// target's lock. No key reads such an edge, so nothing meets the cycle while
/// hashing; met halfway, by a run already holding some of its targets, it
/// would wait forever on another run holding the rest. Here another engine
/// holds every target of the cycle, so a run that took or awaited one hangs.
#[tokio::test(flavor = "multi_thread")]
async fn runtime_cycle_refused_before_any_lock_across_two_engines() {
    let build = [
        needing("a", "b"),
        needing("b", "c"),
        needing("c", "d"),
        needing("d", "a"),
    ]
    .join("\n");
    assert_refused_while_held(&build, &["a", "b", "c", "d"], &["a", "c"]).await;
}

/// The same through `${runtime_read://…}`: the producer is built while the
/// reader holds its lock.
#[tokio::test(flavor = "multi_thread")]
async fn runtime_read_cycle_refused_before_any_lock_across_two_engines() {
    let reading = |name: &str, dep: &str| {
        format!(
            r#"target(name = "{name}", driver = "bash", out = "o.txt",
       run = 'printf "${{runtime_read://rt:{dep}}}" > $OUT')"#
        )
    };
    let build = [reading("a", "b"), reading("b", "c"), reading("c", "a")].join("\n");
    assert_refused_while_held(&build, &["a", "b", "c"], &["a", "b"]).await;
}

/// The same for a cache hit whose blobs turn out to be gone, which is rebuilt.
/// `:a` was built before `:x`, which its credential's tool hands down, came to
/// need it. No key reads that, and hashing `:a` walks no credential, so it is
/// still a hit.
#[tokio::test(flavor = "multi_thread")]
async fn credential_cycle_refused_when_a_hit_has_to_be_rebuilt() {
    // Large enough, compressed too, for the cache to store it as a file.
    let declared = format!(
        r##"target(name = "a", driver = "bash", out = "o.txt", credentials = [":c"],
       run = "head -c 20000000 /dev/urandom > $OUT")
target(name = "c", driver = "auth.credential", sources = [{TOOL_SOURCE}],
       present = {{"env": {{"T": "${{t}}"}}}})
target(name = "cli", driver = "bash", out = "cli", transitive = {{"tools": [":x"]}},
       run = """printf "#!/bin/sh\necho '{{\\"t\\":\\"v\\"}}'\n" > $OUT && chmod +x $OUT""")"##
    );
    let leaf = r#"target(name = "x", driver = "bash", run = "echo ok > $OUT", out = "o.txt")"#;
    let ws = Workspace::new();
    ws.write_build_file("rt", &[&declared, leaf].join("\n"));
    ws.run_drained("//rt:a").await.expect("no cycle yet");
    let built = key_of_a(&ws.engine).await;

    ws.write_build_file("rt", &[declared, needing("x", "a")].join("\n"));
    let rebuilt = ws.reopen().expect("an engine that reads the edit");
    // Only what is stored as a file: the manifest is a row, and stays.
    let blobs = ws.local_cache_dir().join("blobs/rt/__target_a");
    std::fs::remove_dir_all(blobs).expect("the output is a file, removed");

    assert_eq!(built, key_of_a(&rebuilt).await, ":a must still be a hit");

    assert_engine_refuses_while_held(&ws, &rebuilt, &["a", "cli", "x"], &["a"], &[false]).await;
}

async fn key_of_a(engine: &Arc<Engine>) -> String {
    let meta = Arc::clone(engine)
        .meta(engine.new_state(), &addr("//rt:a"))
        .await;
    meta.expect("the key of :a").hashin.clone()
}

/// A target whose run needs `:<dep>`, which its key does not read.
fn needing(name: &str, dep: &str) -> String {
    format!(
        r#"target(name = "{name}", driver = "bash", run = "echo ok > $OUT", out = "o.txt", runtime_deps = [":{dep}"])"#
    )
}

/// `:a`, whose run needs the credential `:c` of `sources`.
fn consumer_of(sources: &str) -> String {
    format!(
        r#"target(name = "a", driver = "bash", run = "echo ok > $OUT", out = "o.txt", credentials = [":c"])
target(name = "c", driver = "auth.credential", sources = [{sources}],
       present = {{"env": {{"T": "${{t}}"}}}})"#
    )
}

/// The source running `:cli`, whose build needs nothing and which hands down
/// `:x` as a tool, and `:x`'s own dep on the consumer.
const TOOL_SOURCE: &str = r#"heph.auth.exec(["cli"], fields = {"t": "t"}, tools = ["//rt:cli"])"#;

/// The credential `:c2`, which a source of another credential needs.
fn nested_credential() -> String {
    format!(
        r#"target(name = "c2", driver = "auth.credential", sources = [{TOOL_SOURCE}],
       present = {{"env": {{"T2": "${{t}}"}}}})"#
    )
}

fn cli_handing_down(what: &str) -> String {
    format!(
        r#"target(name = "cli", driver = "bash", out = "cli", transitive = {{"{what}": [":x"]}},
       run = "printf '#!/bin/sh\necho {{}}' > $OUT && chmod +x $OUT")"#
    )
}

/// The same through what a credential's tools hand down: the build of the
/// consumer holds its lock while the credential's tools build.
#[tokio::test(flavor = "multi_thread")]
async fn credential_tools_cycle_refused_before_any_lock_across_two_engines() {
    for what in ["tools", "deps"] {
        let build = [
            consumer_of(TOOL_SOURCE),
            cli_handing_down(what),
            needing("x", "a"),
        ]
        .join("\n");
        assert_refused_while_held(&build, &["a", "cli", "x"], &["a", "x"]).await;
    }
}

/// The same through a credential's producer, which runs while its consumer
/// holds its lock, and through a credential of that producer's.
#[tokio::test(flavor = "multi_thread")]
async fn credential_producer_cycle_refused_before_any_lock_across_two_engines() {
    let mint = |more: &str| {
        format!(
            r#"target(name = "mint", driver = "bash", cache = False, out = {{"credential": "cred.json"}},
       run = "echo '{{}}' > cred.json", {more})"#
        )
    };
    let direct = [
        consumer_of(r#""//rt:mint""#),
        mint(r#"runtime_deps = [":x"]"#),
        needing("x", "a"),
    ]
    .join("\n");
    assert_refused_while_held(&direct, &["a", "mint", "x"], &["a", "x", "mint"]).await;

    let nested = [
        consumer_of(r#""//rt:mint""#),
        mint(r#"credentials = [":c2"]"#),
        nested_credential(),
        cli_handing_down("tools"),
        needing("x", "a"),
    ]
    .join("\n");
    assert_refused_while_held(&nested, &["a", "mint", "cli", "x"], &["a", "x"]).await;
}

/// Only the source a credential uses is part of a cycle: one that does not
/// apply here is never built, so a chain naming it builds.
#[tokio::test(flavor = "multi_thread")]
async fn a_cycle_through_a_source_that_does_not_apply_is_no_error() {
    // Known without a probe.
    assert_builds_past_source(
        r#"heph.auth.exec(["cli"], fields = {"t": "t"}, tools = [":cli"],
                          when = "env:HEPH_E2E_NEVER_SET")"#,
    )
    .await;
    // Known only by probing it: its program is not on the host.
    assert_builds_past_source(
        r#"heph.auth.exec(["heph-e2e-no-such-program"], fields = {"t": "t"}, credentials = [":c2"])"#,
    )
    .await;
}

/// `:a` and `:x`, whose runs need each other through `source` of `:c`, build
/// with the source below it.
async fn assert_builds_past_source(source: &str) {
    let ws = Workspace::new();
    ws.write_build_file(
        "rt",
        &[
            consumer_of(&format!(
                r#"{source},
                   heph.auth.exec(["sh", "-c", "printf '{{\"t\":\"v\"}}'"], fields = {{"t": "t"}})"#,
            )),
            nested_credential(),
            cli_handing_down("tools"),
            needing("x", "a"),
        ]
        .join("\n"),
    );
    for name in ["//rt:a", "//rt:x"] {
        let (target, opts) = (addr(name), ResultOptions::default());
        let run = Arc::clone(&ws.engine).result_addr(
            ws.engine.new_state(),
            &target,
            OutputMatcher::All,
            &opts,
        );
        let res = tokio::time::timeout(Duration::from_secs(30), run)
            .await
            .unwrap_or_else(|_| panic!("{name} hung"));
        if let Err(e) = res {
            panic!("{name} must build: {e:#}");
        }
    }
}

/// Runs `entries` of `rt/BUILD`, plain and forced, while another engine holds
/// the lock of each of `targets`: each must end in a cycle error.
async fn assert_refused_while_held(build: &str, targets: &[&str], entries: &[&str]) {
    let ws = Workspace::new();
    ws.write_build_file("rt", build);
    let engine = Arc::clone(&ws.engine);
    assert_engine_refuses_while_held(&ws, &engine, targets, entries, &[false, true]).await;
}

/// [`assert_refused_while_held`] on `engine` of `ws`, for each of `forces`.
async fn assert_engine_refuses_while_held(
    ws: &Workspace,
    engine: &Arc<Engine>,
    targets: &[&str],
    entries: &[&str],
    forces: &[bool],
) {
    let other = ws.reopen().expect("a second engine");
    let other_rs = other.new_state();
    let mut held = Vec::new();
    for name in targets {
        let target = addr(&format!("//rt:{name}"));
        held.push(
            other
                .result_lock()
                .lock_target(&target, other_rs.ctoken())
                .await
                .expect("a free target lock"),
        );
    }

    for &force in forces {
        for name in entries {
            let target = addr(&format!("//rt:{name}"));
            let opts = ResultOptions {
                force,
                ..ResultOptions::default()
            };
            let matcher = Matcher::Addr(target.clone());
            let run =
                Arc::clone(engine).result(engine.new_state(), &matcher, OutputMatcher::All, &opts);
            let res = tokio::time::timeout(Duration::from_secs(30), run)
                .await
                .unwrap_or_else(|_| panic!("{target} (force: {force}) waited for a lock"));
            let Err(e) = res else {
                panic!("{target} (force: {force}) must fail on its cycle");
            };
            let shown = format!("{e:#}");
            assert!(shown.contains("cyclic"), "{target}: {shown}");
        }
    }
    drop(held);
}

/// GRAPH-05/07: a cycle is one record, against the requested target, whose
/// text names the whole cycle once; a self-cycle is recorded the same way,
/// so it is counted as failed rather than shown as done.
#[tokio::test]
async fn cycle_reported_once_with_whole_path() {
    let ws = cyc_ws();
    for (a, path) in [
        ("//cyc:w", "//cyc:w → //cyc:x → //cyc:y → //cyc:z → //cyc:w"),
        ("//cyc:p", "//cyc:p → //cyc:q → //cyc:p"),
        ("//cyc:self", "//cyc:self → //cyc:self"),
    ] {
        let (err, failures) = run(&ws, a).await;
        let [f] = failures.as_slice() else {
            panic!("{a}: one record, got {failures:#?}");
        };
        assert_eq!(f.culprit().to_string(), a);
        let text = crate::common::failure_text(f);
        assert_eq!(text.matches(path).count(), 1, "{a}: the path once: {text}");
        assert_eq!(text.matches("cyclic").count(), 1, "{a}: one cause: {text}");
        let shown = format!("{err:#}");
        assert_eq!(shown.matches("cyclic").count(), 1, "{a}: {shown}");
    }
}

/// `rt/BUILD` for [`crossed_walks`]: `:t` uses `:ca` and `:cb`. `:ca`'s first
/// source is never used, but may be until it is probed, and reaches `//gen:ta`.
/// `:r1` and `:r2`, which `get` of `//gen:ta` and of `//gen:tb` builds, each
/// use the credential the other one's walk is for.
fn crossed_build(cb: &str) -> String {
    format!(
        r#"UNUSED = lambda via: [
    heph.auth.exec(["heph-e2e-no-such-program"], fields = {{"t": "t"}}, credentials = [via]),
    heph.auth.exec(["sh", "-c", "printf '{{\"t\":\"v\"}}'"], fields = {{"t": "t"}}),
]
[target(name = n, driver = "auth.credential", sources = s, present = {{"env": {{v: "${{t}}"}}}})
 for n, v, s in [
    ("ca", "A", UNUSED(":ca2")),
    ("ca2", "A2", [heph.auth.exec(["ta"], fields = {{"t": "t"}}, tools = ["//gen:ta"])]),
    ("cb", "B", {cb}),
    ("cb2", "B2", [heph.auth.exec(["tb"], fields = {{"t": "t"}}, tools = ["//gen:tb"])]),
]]
[target(name = n, driver = "bash", run = "echo ok > $OUT", out = n + ".txt", credentials = c)
 for n, c in [("t", [":ca", ":cb"]), ("r1", [":cb"]), ("r2", [":ca"])]]
{x}"#,
        x = needing("x", "t"),
    )
}

/// An engine builder over [`crossed_build`], with `//gen:ta` and `//gen:tb`,
/// whose `get`s wait for a permit of `held`. `//gen:tb` needs `:x`, so `:t`.
fn crossed_walks(held: &Arc<Semaphore>) -> anyhow::Result<(WorkspaceBuilder, Arc<GetLog>)> {
    let tool = |name: &str, deps: &[&str]| Target {
        addr: format!("//gen:{name}"),
        driver: "bash".into(),
        run: Some("printf '#!/bin/sh\necho {}' > $OUT && chmod +x $OUT".into()),
        out: HashMap::from([(String::new(), vec![name.to_owned()])]),
        deps: HashMap::from([(
            String::new(),
            deps.iter().map(|d| (*d).to_owned()).collect(),
        )]),
        ..Default::default()
    };
    let provider = FaultProvider::new(
        vec![tool("ta", &[]), tool("tb", &["//rt:x"])],
        Faults {
            builds: vec![
                (addr("//gen:ta"), addr("//rt:r1")),
                (addr("//gen:tb"), addr("//rt:r2")),
            ],
            held_get: ["//gen:ta", "//gen:tb"]
                .map(|a| (addr(a), Arc::clone(held)))
                .to_vec(),
            ..Faults::default()
        },
    )?;
    let gets = provider.gets();
    let builder = WorkspaceBuilder::new()?
        .with_provider(|init| common::buildfile_provider(init.root.to_path_buf(), init))
        .with_provider(move |_| Box::new(provider))
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_bash().with_host_path(),
        ));
    Ok((builder, gets))
}

/// Build `//rt:t` of [`crossed_build`], letting the two `get`s go on only once
/// both walks wait in one. Another engine holds the locks of `held`.
async fn build_crossed(cb: &str, held: &[&str]) -> anyhow::Result<anyhow::Result<()>> {
    let gate = Arc::new(Semaphore::new(0));
    let (builder, gets) = crossed_walks(&gate)?;
    let ws = builder.build()?;
    ws.write_build_file("rt", &crossed_build(cb));
    let other = crossed_walks(&gate)?.0.build_beside(&ws)?;
    let other_rs = other.new_state();
    let mut locks = Vec::new();
    for name in held {
        let lock = other.result_lock();
        locks.push(lock.lock_target(&addr(name), other_rs.ctoken()).await?);
    }

    let (target, opts) = (addr("//rt:t"), ResultOptions::default());
    let run = Arc::clone(&ws.engine).result_addr(
        ws.engine.new_state(),
        &target,
        OutputMatcher::All,
        &opts,
    );
    let release = async {
        while gets
            .addrs()
            .iter()
            .filter(|a| a.package.as_str() == "gen")
            .count()
            < 2
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        gate.add_permits(1);
    };
    let both = async { tokio::join!(run, release).0 };
    let res = tokio::time::timeout(Duration::from_secs(30), both)
        .await
        .context("//rt:t hung")?;
    drop(locks);
    Ok(res.map(drop))
}

/// The walks of `:t`'s two credentials each build, in a provider's `get`, a
/// target that uses the other credential, so neither ends while both nested
/// builds wait for one. A cycle below the tool one walk was stuck at is still
/// refused before any lock.
#[tokio::test(flavor = "multi_thread")]
async fn a_cycle_below_two_walks_that_wait_on_each_other_is_refused() -> anyhow::Result<()> {
    let cb = r#"[heph.auth.exec(["tb"], fields = {"t": "t"}, tools = ["//gen:tb"])]"#;
    let Err(e) = build_crossed(cb, &["//rt:t", "//rt:x", "//gen:tb"]).await? else {
        anyhow::bail!("//rt:t must fail on its cycle");
    };
    let shown = format!("{e:#}");
    anyhow::ensure!(shown.contains("cyclic"), "{shown}");
    Ok(())
}

/// The same walks, but no source that is used comes back to `:t`.
#[tokio::test(flavor = "multi_thread")]
async fn two_walks_that_wait_on_each_other_do_not_stop_a_build() -> anyhow::Result<()> {
    build_crossed(r#"UNUSED(":cb2")"#, &[]).await?
}
