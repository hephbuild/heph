#![expect(
    clippy::panic_in_result_fn,
    clippy::panic,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! `${runtime_read://pkg:name}` end to end: a deferred value read when the
//! consumer runs and never hashed.
//!
//! It differs from `${read://…}` (whose tests are in `tests/deferred.rs`):
//! the producer's content never reaches the consumer's key. So a hit of the
//! consumer, local or remote, builds and reads nothing, and keeps the value it
//! was built with. The producer must still exist on a hit, because input
//! expansion loads its definition.
//!
//! `query`, `inspect def` and `inspect deps` never build the producer either.
//! Those are commands, so their tests are in the root crate's
//! `runtime_read_inspect_cli.rs`.

use std::path::Path;
use std::sync::Arc;

use heph::engine::{Engine, HomeDir, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;

use crate::common::{Workspace, artifact_string, build_engine, drain, failure_tail, failure_text};

/// A producer whose value is `value`.
fn producer(value: &str) -> String {
    format!(
        r#"target(name = "v", driver = "bash", out = "value.txt", run = "printf '{value}' > value.txt")
target(name = "other", driver = "bash", out = "o.txt", run = "true > o.txt")
"#
    )
}

/// A producer that fails, saying so in its log.
const FAILING_PRODUCER: &str = r#"target(name = "v", driver = "bash", out = "value.txt", run = "echo 'producer is broken' >&2; exit 1")
target(name = "other", driver = "bash", out = "o.txt", run = "true > o.txt")
"#;

/// A cached consumer that writes the value. A new run would write the
/// producer's current value, so an old value after a producer change proves
/// a hit.
const CONSUMER: &str = r#"target(name = "a", driver = "bash", out = "a.txt", run = 'printf "got:${runtime_read://infra:v}" > $OUT')"#;

/// Run `addr` on `engine`; on failure, the recorded failures' text and log
/// tails, as the CLI renders them.
async fn run(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    let parsed = parse_addr(addr)?;
    let rs = engine.new_state();
    let res = Arc::clone(engine)
        .result_addr(
            rs.clone(),
            &parsed,
            OutputMatcher::All,
            &ResultOptions::default(),
        )
        .await;
    match res {
        Ok(r) => {
            drain(rs).await;
            Ok(artifact_string(&r))
        }
        Err(err) => {
            let mut msg = format!("{err:#}");
            for f in rs.take_failures() {
                msg.push_str(&format!("\n{}: {}", f.addr.format(), failure_text(&f)));
                if let Some(tail) = failure_tail(&f) {
                    msg.push_str(&format!("\nlast log lines:\n{}", tail.text));
                }
            }
            Err(anyhow::anyhow!("{msg}"))
        }
    }
}

async fn run_err(engine: &Arc<Engine>, addr: &str) -> String {
    match run(engine, addr).await {
        Ok(out) => panic!("{addr} must fail, got {out:?}"),
        Err(e) => format!("{e:#}"),
    }
}

async fn hashin(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    Ok(Arc::clone(engine)
        .meta(engine.new_state(), &parse_addr(addr)?)
        .await?
        .hashin)
}

/// The error of `get_def`, which refuses a reference in a field that does not
/// take one.
async fn link_error(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    Arc::clone(engine)
        .get_def(engine.new_state(), &parse_addr(addr)?)
        .await
        .err()
        .map(|e| format!("{e:#}"))
        .ok_or_else(|| anyhow::anyhow!("{addr}: must be refused at link"))
}

fn write_build(root: &Path, pkg: &str, content: &str) {
    let dir = root.join(pkg);
    std::fs::create_dir_all(&dir).expect("mkdir pkg");
    std::fs::write(dir.join("BUILD"), content).expect("write BUILD");
}

/// The value reaches the consumer's command.
#[tokio::test]
async fn runtime_read_value_is_substituted() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("infra", &producer("one"));
    ws.write_build_file("app", CONSUMER);
    assert_eq!(run(&ws.engine, "//app:a").await?, "got:one");
    Ok(())
}

/// The producer's content is not in the consumer's key. So after the producer
/// changes, the consumer is still a hit, with the value it was built with.
#[tokio::test]
async fn runtime_read_producer_change_is_a_cache_hit() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("infra", &producer("one"));
    ws.write_build_file("app", CONSUMER);
    assert_eq!(run(&ws.engine, "//app:a").await?, "got:one");
    let before = hashin(&ws.engine, "//app:a").await?;

    ws.write_build_file("infra", &producer("two"));
    let engine = ws.reopen()?;
    // The control: the producer did change.
    assert_eq!(run(&engine, "//infra:v").await?, "two");
    assert_eq!(hashin(&engine, "//app:a").await?, before);
    assert_eq!(
        run(&engine, "//app:a").await?,
        "got:one",
        "a consumer hit keeps the value it was built with"
    );
    Ok(())
}

/// A hit builds nothing, so a producer that fails does not fail it.
#[tokio::test]
async fn runtime_read_hit_survives_a_failing_producer() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("infra", &producer("one"));
    ws.write_build_file("app", CONSUMER);
    assert_eq!(run(&ws.engine, "//app:a").await?, "got:one");

    ws.write_build_file("infra", FAILING_PRODUCER);
    let engine = ws.reopen()?;
    run_err(&engine, "//infra:v").await;
    assert_eq!(run(&engine, "//app:a").await?, "got:one");
    Ok(())
}

/// A remote hit builds nothing either. With an empty local cache, the consumer
/// is a remote hit, and the producer, which would fail, is never built.
#[tokio::test]
async fn runtime_read_remote_hit_builds_nothing() -> anyhow::Result<()> {
    let root = tempfile::tempdir()?;
    let remote = tempfile::tempdir()?;
    let remote_uri = format!("file://{}", remote.path().display());
    write_build(root.path(), "infra", &producer("one"));
    write_build(root.path(), "app", CONSUMER);

    let cold = build_engine(root.path(), &remote_uri);
    assert_eq!(run(&cold, "//app:a").await?, "got:one");
    drop(cold);
    std::fs::remove_dir_all(HomeDir::for_tests(root.path()).join("cache"))?;

    write_build(root.path(), "infra", FAILING_PRODUCER);
    let warm = build_engine(root.path(), &remote_uri);
    assert_eq!(run(&warm, "//app:a").await?, "got:one");
    // The control: the producer does fail when something builds it.
    let err = run_err(&warm, "//infra:v").await;
    assert!(err.contains("producer is broken"), "{err}");
    Ok(())
}

/// On a miss the producer is built, and its failure fails the consumer. The
/// error names the producer and shows its log.
#[tokio::test]
async fn runtime_read_producer_failure_fails_a_miss() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("infra", FAILING_PRODUCER);
    ws.write_build_file("app", CONSUMER);
    let err = run_err(&ws.engine, "//app:a").await;
    assert!(err.contains("//infra:v"), "{err}");
    assert!(err.contains("producer is broken"), "{err}");
    Ok(())
}

/// The engine memoizes a producer's value per hashin, but not a failed read.
/// If the producer later succeeds under the same hashin, the next request on
/// the same engine (from the LSP or a watch loop) reads the value.
#[tokio::test]
async fn runtime_read_producer_failure_is_retried_by_the_next_request() -> anyhow::Result<()> {
    let ws = Workspace::new();
    // The producer fails while a file outside the workspace exists: its
    // hashin stays the same when the file goes.
    let flag_dir = hcore::fsutil::tempdir()?;
    let flag = flag_dir.path().join("broken");
    std::fs::write(&flag, "")?;
    ws.write_build_file(
        "infra",
        &format!(
            r#"target(name = "v", driver = "bash", out = "value.txt", run = "if [ -e '{}' ]; then echo 'producer is broken' >&2; exit 1; fi; printf ok > value.txt")
"#,
            flag.display()
        ),
    );
    ws.write_build_file("app", CONSUMER);
    let err = run_err(&ws.engine, "//app:a").await;
    assert!(err.contains("producer is broken"), "{err}");

    std::fs::remove_file(&flag)?;
    assert_eq!(run(&ws.engine, "//app:a").await?, "got:ok");
    Ok(())
}

/// The engine does not memoize a cancelled read either. The request is
/// cancelled while its consumer waits for the producer. The next request on the
/// same engine, under the same producer hashin, reads the value.
#[tokio::test]
async fn runtime_read_cancelled_read_is_retried_by_the_next_request() -> anyhow::Result<()> {
    use anyhow::Context as _;
    use std::time::Duration;

    let ws = Workspace::new();
    // Files outside the workspace: the producer holds while `hold` exists,
    // and says it started by creating `started`. Neither moves its hashin.
    let flag_dir = hcore::fsutil::tempdir()?;
    let hold = flag_dir.path().join("hold");
    let started = flag_dir.path().join("started");
    std::fs::write(&hold, "")?;
    ws.write_build_file(
        "infra",
        &format!(
            r#"target(name = "v", driver = "bash", out = "value.txt", run = "touch '{}'; while [ -e '{}' ]; do sleep 0.05; done; printf ok > value.txt")
"#,
            started.display(),
            hold.display()
        ),
    );
    ws.write_build_file("app", CONSUMER);

    let rs = ws.engine.new_state();
    let addr = parse_addr("//app:a")?;
    let ropts = ResultOptions::default();
    let first = Arc::clone(&ws.engine).result_addr(rs.clone(), &addr, OutputMatcher::All, &ropts);
    let cancel = async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        rs.ctoken().cancel();
    };
    let (res, ()) = tokio::time::timeout(Duration::from_secs(120), async {
        tokio::join!(first, cancel)
    })
    .await
    .context("the cancelled request never returned")?;
    assert!(res.is_err(), "a cancelled request must not succeed");
    drop(rs);

    std::fs::remove_file(&hold)?;
    assert_eq!(run(&ws.engine, "//app:a").await?, "got:ok");
    Ok(())
}

/// A hit never builds the producer, but input expansion still loads its
/// definition. So a deleted producer fails a hit too.
#[tokio::test]
async fn runtime_read_hit_with_a_deleted_producer_fails() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("infra", &producer("one"));
    ws.write_build_file("app", CONSUMER);
    assert_eq!(run(&ws.engine, "//app:a").await?, "got:one");

    ws.write_build_file(
        "infra",
        r#"target(name = "other", driver = "bash", out = "o.txt", run = "true > o.txt")"#,
    );
    let engine = ws.reopen()?;
    let err = run_err(&engine, "//app:a").await;
    assert!(
        err.contains("depends on //infra:v, which no provider defines"),
        "{err}"
    );
    Ok(())
}

/// A transparent group producer expands to its member, and the edge through it
/// is still not hashed. The value arrives, and after the member changes the
/// consumer is still a hit.
#[tokio::test]
async fn runtime_read_through_a_group_producer() -> anyhow::Result<()> {
    let ws = Workspace::new();
    let group = r#"target(name = "g", driver = "group", deps = ["//infra:v"])"#;
    ws.write_build_file("infra", &format!("{}{group}\n", producer("one")));
    ws.write_build_file(
        "app",
        r#"target(name = "a", driver = "bash", out = "a.txt", run = 'printf "got:${runtime_read://infra:g}" > $OUT')"#,
    );
    assert_eq!(run(&ws.engine, "//app:a").await?, "got:one");
    let before = hashin(&ws.engine, "//app:a").await?;

    ws.write_build_file("infra", &format!("{}{group}\n", producer("two")));
    let engine = ws.reopen()?;
    assert_eq!(hashin(&engine, "//app:a").await?, before);
    assert_eq!(run(&engine, "//app:a").await?, "got:one");
    Ok(())
}

/// A runtime read is refused wherever any deferred reference is: `out` and
/// `deps` shape the graph, `runner` is never deferrable, and a dependency's
/// `transitive` takes no deferred reference.
#[tokio::test]
async fn runtime_read_refused_in_out_deps_runner_transitive() -> anyhow::Result<()> {
    let ws = Workspace::new();
    ws.write_build_file("infra", &producer("one"));
    ws.write_build_file(
        "app",
        r#"
target(name = "out", driver = "bash", run = "true", out = "${runtime_read://infra:v}")
target(name = "deps", driver = "bash", run = "true", out = [], deps = ["${runtime_read://infra:v}"])
target(name = "runner", driver = "bash", run = "true", out = [], runner = "${runtime_read://infra:v}")
target(name = "tr", driver = "bash", run = "echo x > $OUT", out = "tr.txt",
       transitive = {"env": {"R": "${runtime_read://infra:v}"}})
target(name = "transitive", driver = "bash", run = "echo x > $OUT", out = "c.txt", deps = ["//app:tr"])
"#,
    );
    for (addr, needles) in [
        (
            "//app:out",
            &["parse `out`", "deferred value reference"][..],
        ),
        ("//app:deps", &["parse `deps`", "deferred value reference"]),
        (
            "//app:runner",
            &["parse `runner`", "deferred value reference"],
        ),
        (
            "//app:transitive",
            &["`transitive` has a reference in `env.R`, `${runtime_read://infra:v}`"],
        ),
    ] {
        let err = link_error(&ws.engine, addr).await?;
        for needle in needles {
            assert!(err.contains(needle), "{addr}: missing {needle:?} in {err}");
        }
    }
    Ok(())
}
