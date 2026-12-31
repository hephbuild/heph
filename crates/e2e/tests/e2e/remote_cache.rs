//! End-to-end remote cache tests over a `file://` backend. The first one runs a
//! cold, a warm and a hot build, with separate engines over the same root:
//!
//! - **cold**: every cache is empty. The target executes. Its artifacts are
//!   written to the local cache, and a background task pushes them to the remote.
//! - **warm**: a fresh engine (empty in-memory cache) with the on-disk local
//!   cache deleted, so the local cache misses. The revision is pulled from the
//!   remote into the local cache, and the target does not execute.
//! - **hot**: the warm engine again. The local cache alone gives the hit.
//!
//! The target's output is a random value, so a second execution would produce a
//! different output. An output that is the same across runs therefore proves
//! that the result came from a cache.

use crate::common::{artifact_string, build_engine, build_engine_with_remote, run_drain};
use heph::engine::HomeDir;
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::pluginexec;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Count the objects (files) under a `file://` cache directory.
fn remote_object_count(dir: &Path) -> usize {
    let mut count = 0;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            count += remote_object_count(&path);
        } else {
            count += 1;
        }
    }
    count
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_cache_cold_warm_hot() {
    let root = tempfile::tempdir().expect("root tempdir");
    let remote = tempfile::tempdir().expect("remote tempdir");
    let remote_uri = format!("file://{}", remote.path().display());

    // The output is a random value, so an unchanged output came from a cache.
    std::fs::create_dir_all(root.path().join("pkg")).expect("mkdir pkg");
    std::fs::write(
        root.path().join("pkg").join("BUILD"),
        r#"target(name = "t", driver = "bash", run = "echo $RANDOM$RANDOM$RANDOM > $OUT", out = "out.txt")"#,
    )
    .expect("write BUILD");

    // ---- COLD: every cache is empty: execute, write local and remote. ----
    let cold = build_engine(root.path(), &remote_uri);
    let out_cold = run_drain(&cold, "//pkg:t").await;
    assert!(!out_cold.trim().is_empty(), "cold run produced no output");
    assert!(
        remote_object_count(remote.path()) > 0,
        "cold run must populate the remote cache"
    );
    // Drop the cold engine (and its in-memory cache tier) before the warm run.
    drop(cold);

    // Delete the on-disk local cache so the warm run cannot hit it locally.
    std::fs::remove_dir_all(HomeDir::for_tests(root.path()).join("cache")).expect("rm local cache");

    // ---- WARM: a fresh engine and no local cache: pull from the remote. ----
    let warm = build_engine(root.path(), &remote_uri);
    let out_warm = run_drain(&warm, "//pkg:t").await;
    assert_eq!(
        out_warm, out_cold,
        "warm run must serve the remote-cached output, not re-execute"
    );

    // ---- HOT: the same engine again: a local cache hit. ----
    let out_hot = run_drain(&warm, "//pkg:t").await;
    assert_eq!(
        out_hot, out_cold,
        "hot run must serve the local-cached output"
    );
}

/// A dependent's key holds the hashouts of its deps, so every source of a dep's
/// result must report the same hashouts. The sources are the fresh run that built
/// it, the local manifest that a later invocation reads, and the remote manifest
/// that an empty local cache pulls. If one of them drops a support file or adds a
/// log, the dependent gets another key per source. It then misses on every
/// machine except the one that built it.
///
/// `dep` has two named output groups and a support file. `top` picks one of the
/// groups, `top_y` the other and `top_all` none. Each key holds only the entries
/// that its selection picks, so a source that loses the group of an entry also
/// changes the keys. Each dependent prints a random value, so an unchanged output
/// proves a cache hit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dependents_key_is_the_same_from_a_fresh_run_a_local_hit_and_a_remote_hit() {
    let root = tempfile::tempdir().expect("root tempdir");
    let remote = tempfile::tempdir().expect("remote tempdir");
    let remote_uri = format!("file://{}", remote.path().display());
    std::fs::create_dir_all(root.path().join("pkg")).expect("mkdir pkg");
    std::fs::write(
        root.path().join("pkg").join("BUILD"),
        r#"
target(
    name = "dep",
    driver = "bash",
    run = "printf aye > a.txt && printf bee > b.txt && printf sea > c.txt",
    out = {"x": "a.txt", "y": "b.txt"},
    support_files = ["c.txt"],
)
target(
    name = "top",
    driver = "bash",
    deps = [":dep|x"],
    run = 'cat "$SRC" > $OUT && echo $RANDOM$RANDOM$RANDOM >> $OUT',
    out = "top.txt",
)
target(
    name = "top_y",
    driver = "bash",
    deps = [":dep|y"],
    run = 'cat "$SRC" > $OUT && echo $RANDOM$RANDOM$RANDOM >> $OUT',
    out = "top_y.txt",
)
target(
    name = "top_all",
    driver = "bash",
    deps = [":dep"],
    run = 'echo $RANDOM$RANDOM$RANDOM > $OUT',
    out = "top_all.txt",
)
"#,
    )
    .expect("write BUILD");
    const TOPS: [&str; 3] = ["//pkg:top", "//pkg:top_y", "//pkg:top_all"];

    // Cold: `dep` and every dependent execute on one request. Each key comes from
    // the metas of `dep`'s fresh run.
    let cold = build_engine(root.path(), &remote_uri);
    let built_cold = outs_and_keys(&cold, &TOPS).await;
    assert!(
        built_cold[0].0.starts_with("aye"),
        "top read dep|x: {built_cold:?}"
    );
    assert!(
        built_cold[1].0.starts_with("bee"),
        "top_y read dep|y: {built_cold:?}"
    );
    drop(cold);

    // Local hit: the next invocation reads `dep`'s metas from its local
    // manifest. No remote, so nothing can come from there.
    let local = build_engine_with_remote(root.path(), None);
    let built_local = outs_and_keys(&local, &TOPS).await;
    drop(local);
    for ((addr, cold), local) in TOPS.iter().zip(&built_cold).zip(&built_local) {
        assert_eq!(
            local.1, cold.1,
            "a local hit keys `{addr}` as the fresh run did"
        );
        assert_eq!(local.0, cold.0, "`{addr}` was a local cache hit");
    }

    // Remote hit: an empty local cache pulls `dep`'s manifest, and each
    // dependent's, from the remote.
    std::fs::remove_dir_all(HomeDir::for_tests(root.path()).join("cache")).expect("rm local cache");
    let warm = build_engine(root.path(), &remote_uri);
    let built_remote = outs_and_keys(&warm, &TOPS).await;
    for ((addr, cold), remote) in TOPS.iter().zip(&built_cold).zip(&built_remote) {
        assert_eq!(
            remote.1, cold.1,
            "a remote hit keys `{addr}` as the fresh run did"
        );
        assert_eq!(remote.0, cold.0, "`{addr}` was a remote cache hit");
    }
}

/// Builds `addrs` concurrently on one request and drains the background uploads.
/// Returns each target's artifact string and the `hashin` that the request keyed
/// it on.
async fn outs_and_keys(
    engine: &Arc<heph::engine::Engine>,
    addrs: &[&str],
) -> Vec<(String, String)> {
    let rs = engine.new_state();
    let futs = addrs.iter().map(|a| {
        let (engine, rs) = (Arc::clone(engine), Arc::clone(&rs));
        async move {
            let addr = heph::htaddr::parse_addr(a).expect("parse addr");
            let r = Arc::clone(&engine)
                .result_addr(
                    Arc::clone(&rs),
                    &addr,
                    heph::engine::OutputMatcher::All,
                    &heph::engine::ResultOptions::default(),
                )
                .await
                .expect("run target");
            let out = artifact_string(&r);
            drop(r);
            let hashin = engine
                .meta(rs, &addr)
                .await
                .expect("hashin of the run")
                .hashin;
            (out, hashin)
        }
    });
    let built = futures::future::join_all(futs).await;
    crate::common::drain(rs).await;
    built
}

/// Total bytes of every file under `dir`.
fn dir_bytes(dir: &Path) -> u64 {
    let mut bytes = 0;
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            bytes += dir_bytes(&path);
        } else if let Ok(meta) = entry.metadata() {
            bytes += meta.len();
        }
    }
    bytes
}

/// A remote hit must not download output blobs that nobody reads.
///
/// `top` depends on `dep`, and `dep`'s output is several MiB. When `top` is a
/// cache hit, `dep` is resolved only for `top`'s `hashin`. The `hashout` of `dep`
/// comes from its manifest, so none of its output bytes are needed. The local
/// cache must therefore stay small: only the manifests and the blob that `top`
/// returns are downloaded.
///
/// A request for `dep`'s own output then pulls that blob, with the same bytes.
/// This proves that the download is only deferred and nothing is lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_pull_is_lazy_per_output() {
    let root = tempfile::tempdir().expect("root tempdir");
    let remote = tempfile::tempdir().expect("remote tempdir");
    let remote_uri = format!("file://{}", remote.path().display());

    // `dep`'s output is large, so that its download shows in the byte count of the
    // local cache. It is random, so that the same output later proves a cache hit.
    std::fs::create_dir_all(root.path().join("pkg")).expect("mkdir pkg");
    std::fs::write(
        root.path().join("pkg").join("BUILD"),
        r#"
target(
    name = "dep",
    driver = "bash",
    run = "head -c 3000000 /dev/urandom | base64 > $OUT_BIG; echo small > $OUT_SMALL",
    out = {"big": "dep.txt", "small": "small.txt"},
)

target(
    name = "top",
    driver = "bash",
    run = "echo $RANDOM$RANDOM$RANDOM$(wc -c < $SRC_DEP) > $OUT",
    deps = {"dep": ":dep|big"},
    out = "top.txt",
)

target(
    name = "top_small",
    driver = "bash",
    run = "echo $RANDOM$RANDOM$RANDOM$(cat $SRC_DEP) > $OUT",
    deps = {"dep": ":dep|small"},
    out = "top_small.txt",
)
"#,
    )
    .expect("write BUILD");

    // ---- COLD: build all three, push them to the remote. ----
    let cold = build_engine(root.path(), &remote_uri);
    let top_cold = run_drain(&cold, "//pkg:top").await;
    let top_small_cold = run_drain(&cold, "//pkg:top_small").await;
    let dep_cold = run_drain(&cold, "//pkg:dep").await;
    let dep_bytes = dep_cold.len() as u64;
    assert!(
        dep_bytes > 3_000_000,
        "dep output should be multi-MiB, got {dep_bytes} bytes"
    );
    drop(cold);

    let local_cache = HomeDir::for_tests(root.path()).join("cache");
    std::fs::remove_dir_all(&local_cache).expect("rm local cache");

    // ---- WARM: `top` is a remote hit; `dep` is only needed for its hashout. ----
    let warm = build_engine(root.path(), &remote_uri);
    let top_warm = run_drain(&warm, "//pkg:top").await;
    assert_eq!(
        top_warm, top_cold,
        "warm run must serve the remote-cached output, not re-execute"
    );
    let top_small_warm = run_drain(&warm, "//pkg:top_small").await;
    assert_eq!(
        top_small_warm, top_small_cold,
        "a consumer of the other group is a remote hit too"
    );

    let after_top = dir_bytes(&local_cache);
    assert!(
        after_top < dep_bytes / 2,
        "resolving //pkg:top and //pkg:top_small pulled {after_top} bytes into \
         the local cache — //pkg:dep's {dep_bytes}-byte output was downloaded \
         despite only its hashouts being needed"
    );

    // ---- Asking for dep's small group pulls that group alone. ----
    let rs = warm.new_state();
    let small = Arc::clone(&warm)
        .result_addr(
            rs.clone(),
            &heph::htaddr::parse_addr("//pkg:dep").expect("parse addr"),
            heph::engine::OutputMatcher::Exact(vec!["small".to_string()]),
            &heph::engine::ResultOptions::default(),
        )
        .await
        .expect("dep|small");
    assert_eq!(artifact_string(&small), "small\n");
    drop(small);
    crate::common::drain(rs).await;
    let after_small = dir_bytes(&local_cache);
    assert!(
        after_small < dep_bytes / 2,
        "pulling //pkg:dep|small downloaded the big group too: {after_small} bytes"
    );

    // ---- Asking for dep's output pulls exactly that blob, on demand. ----
    let dep_warm = run_drain(&warm, "//pkg:dep").await;
    assert_eq!(
        dep_warm, dep_cold,
        "the deferred blob must still be pullable, byte-identical"
    );
    assert!(
        dir_bytes(&local_cache) > dep_bytes / 2,
        "asking for dep's output must actually download it"
    );
}

/// Without a remote, a run after the local cache is deleted executes the target
/// again and gives a different output. If the output were reproducible, the test
/// of the cold, warm and hot builds would pass without a cache.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn output_is_nondeterministic_without_cache() {
    let root = tempfile::tempdir().expect("root tempdir");
    std::fs::create_dir_all(root.path().join("pkg")).expect("mkdir pkg");
    std::fs::write(
        root.path().join("pkg").join("BUILD"),
        r#"target(name = "t", driver = "bash", run = "echo $RANDOM$RANDOM$RANDOM > $OUT", out = "out.txt")"#,
    )
    .expect("write BUILD");

    // Without `caches:` there is no remote.
    let build_plain = |root: &Path| build_engine_with_remote(root, None);

    let e1 = build_plain(root.path());
    let first = run_drain(&e1, "//pkg:t").await;
    drop(e1);
    std::fs::remove_dir_all(HomeDir::for_tests(root.path()).join("cache")).expect("rm local cache");

    let e2 = build_plain(root.path());
    let second = run_drain(&e2, "//pkg:t").await;

    assert_ne!(
        first, second,
        "without a cache, a fresh run must re-execute and produce a different output"
    );
}

/// Every object file under a `file://` cache directory, as `(file name, bytes)`.
fn remote_objects(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            out.extend(remote_objects(&path));
        } else {
            let name = entry.file_name().to_string_lossy().into_owned();
            out.push((name, std::fs::read(&path).expect("read remote object")));
        }
    }
    out
}

/// Whether `name` is `c<64 hex>.<base>.zst` or `.raw`.
fn is_digest_name(name: &str) -> bool {
    let Some((digest, entry)) = name.strip_prefix('c').and_then(|n| n.split_once('.')) else {
        return false;
    };
    digest.len() == 64
        && digest.bytes().all(|b| b.is_ascii_hexdigit())
        && (entry.ends_with(".zst") || entry.ends_with(".raw"))
}

/// The local cache has v3 manifests and v3 blob names, but the remote keeps the v2
/// format so that an older heph can read it. The upload of a v3 entry writes a
/// `manifest-v2.borsh` that names each blob by the digest of its bytes. An older
/// heph reads those names as opaque. No name on the remote contains `v3.`. A cold
/// local cache pulls the entry and hits.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_upload_names_its_blobs_by_digest_under_a_v2_manifest() {
    let root = tempfile::tempdir().expect("root tempdir");
    let remote = tempfile::tempdir().expect("remote tempdir");
    let remote_uri = format!("file://{}", remote.path().display());
    std::fs::create_dir_all(root.path().join("pkg")).expect("mkdir pkg");
    std::fs::write(
        root.path().join("pkg").join("BUILD"),
        r#"target(name = "t", driver = "bash", run = "echo $RANDOM$RANDOM$RANDOM > $OUT", out = "out.txt")"#,
    )
    .expect("write BUILD");

    let cold = build_engine(root.path(), &remote_uri);
    let out_cold = run_drain(&cold, "//pkg:t").await;
    drop(cold);

    let objects = remote_objects(remote.path());
    let manifests: Vec<&[u8]> = objects
        .iter()
        .filter(|(name, _)| name == "manifest-v2.borsh")
        .map(|(_, bytes)| bytes.as_slice())
        .collect();
    let [manifest] = manifests.as_slice() else {
        panic!("expected one remote manifest-v2.borsh, got {objects:?}");
    };
    let blobs: Vec<&str> = objects
        .iter()
        .map(|(name, _)| name.as_str())
        .filter(|name| *name != "manifest-v2.borsh")
        .collect();
    assert!(!blobs.is_empty(), "the cold run uploads its blobs");
    for name in &blobs {
        assert!(
            is_digest_name(name),
            "remote blob {name} is not named by a digest"
        );
        assert!(
            manifest.windows(name.len()).any(|w| w == name.as_bytes()),
            "the remote manifest names blob {name}"
        );
    }
    assert!(
        !manifest.windows(3).any(|w| w == b"v3."),
        "the remote manifest names no v3 blob"
    );
    assert!(
        objects
            .iter()
            .all(|(name, _)| !name.contains("manifest-v3")),
        "no v3 manifest on the remote"
    );

    // A cold local cache pulls the entry, mirrors it as v3, and hits. A second run
    // of the target would give another random value.
    std::fs::remove_dir_all(HomeDir::for_tests(root.path()).join("cache")).expect("rm local cache");
    let warm = build_engine(root.path(), &remote_uri);
    assert_eq!(
        run_drain(&warm, "//pkg:t").await,
        out_cold,
        "an entry pulled from the remote hits"
    );
    assert_eq!(
        run_drain(&warm, "//pkg:t").await,
        out_cold,
        "and its mirrored v3 entry hits locally"
    );
}

/// A machine mirrors a remote entry without fetching its output. Another machine
/// then builds the same inputs and replaces the entry. When the first machine
/// needs the output, it is gone, so that machine rebuilds. It must never get the
/// other build's bytes under the hashout that it already keyed on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::panic_in_result_fn,
    reason = "a test asserts, and propagates set-up errors with `?`"
)]
async fn a_replaced_remote_entry_never_serves_a_mirrored_one() -> anyhow::Result<()> {
    let remote = tempfile::tempdir()?;
    let uri = format!("file://{}", remote.path().display());
    // `dep` writes what a file outside its inputs says, so three builds of one key
    // give three outputs.
    let says = tempfile::tempdir()?;
    let machine = |name: &str| -> anyhow::Result<tempfile::TempDir> {
        let root = tempfile::tempdir()?;
        std::fs::create_dir_all(root.path().join("pkg"))?;
        std::fs::write(
            root.path().join("pkg").join("BUILD"),
            format!(
                r#"
target(name = "dep", driver = "bash", run = "cat {says}/now > $OUT", out = "dep.txt")
target(name = "top", driver = "bash", deps = [":dep"], run = "echo top > $OUT", out = "top.txt")
"#,
                says = says.path().display()
            ),
        )?;
        std::fs::write(says.path().join("now"), name)?;
        Ok(root)
    };

    let first = machine("one")?;
    let engine = build_engine(first.path(), &uri);
    assert_eq!(run_drain(&engine, "//pkg:top").await, "top\n");
    drop(engine);

    // The reader hits `top`, which needs only `dep`'s hashout: its manifest is
    // mirrored, its blob is not fetched.
    let reader = machine("three")?;
    let engine = build_engine(reader.path(), &uri);
    assert_eq!(run_drain(&engine, "//pkg:top").await, "top\n");
    drop(engine);

    // Another build of the same key replaces the entry, whole.
    std::fs::remove_dir_all(remote.path())?;
    std::fs::create_dir_all(remote.path())?;
    let second = machine("two")?;
    let engine = build_engine(second.path(), &uri);
    assert_eq!(run_drain(&engine, "//pkg:dep").await, "two");
    drop(engine);

    std::fs::write(says.path().join("now"), "three")?;
    let engine = build_engine(reader.path(), &uri);
    let rs = engine.new_state();
    let res = Arc::clone(&engine)
        .result_addr(
            Arc::clone(&rs),
            &heph::htaddr::parse_addr("//pkg:dep")?,
            heph::engine::OutputMatcher::All,
            &heph::engine::ResultOptions::default(),
        )
        .await;
    // The rebuild gives another hashout than the mirrored manifest. It is refused,
    // because a dependent may already have keyed on that manifest. It is not a hit
    // on `two`.
    let err = match res {
        Ok(r) => anyhow::bail!("served {:?}", artifact_string(&r)),
        Err(e) => format!("{e:#}"),
    };
    crate::common::drain(rs).await;
    assert!(err.contains("differs from cached revision"), "{err}");
    drop(engine);

    // This machine's cache holds the rebuild.
    let engine = build_engine(reader.path(), &uri);
    assert_eq!(run_drain(&engine, "//pkg:dep").await, "three");
    Ok(())
}

/// The address of every target a [`Counted`] driver ran, in order.
type Runs = Arc<Mutex<Vec<String>>>;

fn runs_of(runs: &Runs, addr: &str) -> usize {
    runs.lock()
        .expect("runs lock")
        .iter()
        .filter(|a| *a == addr)
        .count()
}

/// The bash driver under the name `counted`, recording each target it runs.
struct Counted {
    bash: pluginexec::Driver,
    runs: Runs,
}

#[async_trait::async_trait]
impl ManagedDriver for Counted {
    fn config(
        &self,
        _req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        Ok(hplugin::driver::ConfigResponse {
            name: "counted".to_string(),
        })
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        ManagedDriver::schema(&self.bash)
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        ManagedDriver::parse(&self.bash, req, ctoken).await
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        ManagedDriver::apply_transitive(&self.bash, req, ctoken).await
    }
    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        self.runs
            .lock()
            .expect("runs lock")
            .push(req.request.target.addr.format());
        ManagedDriver::run(&self.bash, req, ctoken).await
    }
}

/// Two `${runtime_read:}` producers: `v` is cached (and so uploaded), `u` is
/// not, so resolving `u` for any reason runs it.
const UNHASHED_PRODUCERS: &str = r#"
target(name = "v", driver = "counted", out = "v.txt", run = "printf one > v.txt")
target(name = "u", driver = "counted", out = "u.txt", run = "printf two > u.txt", cache = False)
"#;

/// Reads both producers through unhashed edges, plus a random value: an
/// unchanged output proves a cache hit.
const UNHASHED_CONSUMER: &str = r#"
target(
    name = "a",
    driver = "bash",
    out = "a.txt",
    run = 'printf "got:${runtime_read://infra:v}:${runtime_read://infra:u}:$RANDOM$RANDOM$RANDOM" > $OUT',
)
"#;

/// A machine with its own root, home and local cache. It shares `remote`, and
/// records the runs of its producers in `runs`.
fn unhashed_worker(
    remote: &htestkit::RemoteCache,
    runs: &Runs,
) -> anyhow::Result<htestkit::Workspace> {
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_remote_cache(remote.uri())
        .with_provider(|init| crate::common::buildfile_provider(init.root.to_path_buf(), init))
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash().with_host_path()))
        .with_managed_driver(Box::new(Counted {
            bash: pluginexec::Driver::new_bash().with_host_path(),
            runs: Arc::clone(runs),
        }))
        .build()?;
    ws.write_build_file("infra", UNHASHED_PRODUCERS);
    ws.write_build_file("app", UNHASHED_CONSUMER);
    Ok(ws)
}

/// A consumer that hits neither runs nor pulls a producer that it reads through
/// an unhashed `${runtime_read:}` edge. The engine resolves the edge only when it
/// executes the consumer, never for the key.
///
/// (a) Locally: a second request hits and runs neither producer. `u` is
/// uncached, so resolving it at all would run it.
/// (b) On a cold worker (empty local cache, same remote): the consumer is a
/// remote hit, and no producer is run or pulled. Once the remote is emptied, `v`
/// has to run there, so nothing of it reached the local cache.
///
/// `u` separates "not resolved" from "resolved, and hit". With a hashed
/// `${read:}` edge to `u`, this test fails on the run count of `u`. With a hashed
/// edge to `v` alone it still passes: a dep resolved for its key pulls only the
/// hashout of its manifest, lazily and not into the local cache
/// (`remote_pull_is_lazy_per_output`).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::panic_in_result_fn,
    reason = "a test asserts, and propagates set-up errors with `?`"
)]
async fn unhashed_runtime_dep_not_run_or_pulled_on_hit() -> anyhow::Result<()> {
    let remote = htestkit::RemoteCache::new()?;

    // ---- The first build misses, reads both producers, uploads `v` and `a`. ----
    let warm_runs = Runs::default();
    let warm = unhashed_worker(&remote, &warm_runs)?;
    let built = artifact_string(&*warm.run_drained("//app:a").await?);
    assert!(built.starts_with("got:one:two:"), "{built}");
    assert_eq!(runs_of(&warm_runs, "//infra:v"), 1, "a miss reads `v`");
    assert_eq!(runs_of(&warm_runs, "//infra:u"), 1, "a miss reads `u`");
    assert!(remote.object_count() > 0, "the miss uploaded");

    // ---- (a) a second request hits locally and runs no producer. ----
    let local_hit = artifact_string(&*warm.run_drained("//app:a").await?);
    assert_eq!(local_hit, built, "the second request is a cache hit");
    assert_eq!(
        runs_of(&warm_runs, "//infra:u"),
        1,
        "a local hit resolved the uncached `u`"
    );
    assert_eq!(runs_of(&warm_runs, "//infra:v"), 1);

    // ---- (b) a cold worker hits the remote and runs no producer. ----
    let cold_runs = Runs::default();
    let cold = unhashed_worker(&remote, &cold_runs)?;
    let remote_hit = artifact_string(&*cold.run_drained("//app:a").await?);
    assert_eq!(remote_hit, built, "the cold worker is a remote hit");
    assert_eq!(
        *cold_runs.lock().expect("runs lock"),
        Vec::<String>::new(),
        "a remote hit ran a producer"
    );
    let after_hit = cold.local_cache_bytes();

    // Nothing of `v` was pulled: with the remote emptied, asking for `v`
    // finds no local entry and runs it.
    for entry in std::fs::read_dir(remote.path())? {
        let path = entry?.path();
        if path.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    assert_eq!(remote.object_count(), 0);
    let v = artifact_string(&*cold.run_drained("//infra:v").await?);
    assert_eq!(v, "one");
    assert_eq!(
        runs_of(&cold_runs, "//infra:v"),
        1,
        "`v` was a local hit on the cold worker: the consumer's remote hit pulled it"
    );
    assert!(
        cold.local_cache_bytes() > after_hit,
        "building `v` adds it to the local cache ({after_hit} bytes before)"
    );
    Ok(())
}
