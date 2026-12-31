//! `cache.key_on = "inputs"` over the real engine and BUILD files. The
//! dependents of such a target are keyed on its `hashin`, so a machine that has
//! their results never runs it. Most of these targets also have
//! `"remote": False`, which files that work on only one machine need.
//!
//! `//pkg:hp` runs under the counting `hostpaths` driver of [`host_paths`],
//! which takes the place of nix: it declares a host path, and each run writes a
//! new value. So a key made from its real output would differ on every machine.
//!
//! To realize an `"inputs"` target is to make sure that it has run on this
//! machine, because something here needs its files.
//!
//! [`host_paths`]: super::host_paths

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::drain;
use crate::host_paths::{Knobs, engine, write_pkg};
use anyhow::Context as _;
use hcore::hasync::Cancellable;
use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use heph::engine::{Engine, OutputMatcher, PluginParts, ResultOptions};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use heph::{pluginbuildfile, pluginexec};
use hplugin::driver::{self, RunInput, inputartifact};
use hplugin_oci::pluginoci;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// `mid` reads `hp`; `top` reads `mid`.
const BUILD: &str = r#"
target(name = "hp", driver = "hostpaths", run = "echo $RANDOM$RANDOM$RANDOM > $OUT",
       out = "o.txt", cache = {"remote": False, "key_on": "inputs"})
target(name = "mid", driver = "bash", deps = {"in": ["//pkg:hp"]},
       run = "cat $SRC_IN > /dev/null; echo mid > $OUT", out = "m.txt")
target(name = "top", driver = "bash", deps = {"in": ["//pkg:mid"]},
       run = "cat $SRC_IN > $OUT", out = "t.txt")
"#;

/// The `hashin` of `addr` on a request of its own, and what must run before
/// it is used.
async fn key(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<(String, Vec<String>)> {
    let rs = engine.new_state();
    let meta = Arc::clone(engine)
        .meta(rs.clone(), &parse_addr(addr)?)
        .await?;
    drain(rs).await;
    Ok((
        meta.hashin,
        meta.realize.iter().map(|a| a.format()).collect(),
    ))
}

/// Resolve `addr` as a dependent's key does: no files.
async fn resolve(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<()> {
    let rs = engine.new_state();
    Arc::clone(engine)
        .result_addr(
            rs.clone(),
            &parse_addr(addr)?,
            OutputMatcher::None,
            &ResultOptions::default(),
        )
        .await?;
    drain(rs).await;
    Ok(())
}

fn knobs(root: &Path) -> Arc<Knobs> {
    Knobs::new(vec![root.join("store-path")])
}

/// Computing a dependent's key runs nothing, and the key is the same
/// once the target has run. Its `realize` set names the target.
#[tokio::test(flavor = "multi_thread")]
async fn hashin_mode_keys_are_stable() -> anyhow::Result<()> {
    let root = hcore::fsutil::tempdir()?;
    write_pkg(root.path(), BUILD);
    let knobs = knobs(root.path());
    let engine = engine(root.path(), &knobs, None)?;

    let before = key(&engine, "//pkg:mid").await?;
    assert_eq!(knobs.runs("hp"), 0, "keying a dependent ran it");
    assert_eq!(before.1, ["//pkg:hp"]);

    resolve(&engine, "//pkg:hp").await?;
    assert_eq!(knobs.runs("hp"), 1);
    assert_eq!(key(&engine, "//pkg:mid").await?, before);
    Ok(())
}

/// `heph inspect hashin --inputs` says which deps are keyed on their `hashin`,
/// in the records and in the text the debug trace shares, without running
/// them.
#[tokio::test(flavor = "multi_thread")]
async fn key_records_say_what_a_dep_is_keyed_on() -> anyhow::Result<()> {
    let root = hcore::fsutil::tempdir()?;
    write_pkg(root.path(), BUILD);
    let knobs = knobs(root.path());
    let engine = engine(root.path(), &knobs, None)?;
    for (addr, runs, keyed_on, text) in [
        (
            "//pkg:mid",
            0,
            "inputs",
            " selection=all keyed_on=inputs id=",
        ),
        ("//pkg:top", 1, "output", " selection=all id="),
    ] {
        let rs = engine.new_state();
        let report = Arc::clone(&engine)
            .key_report(rs.clone(), &parse_addr(addr)?)
            .await?;
        drain(rs).await;
        let [record] = report.inputs.as_slice() else {
            anyhow::bail!("{addr}: want one input, got {:?}", report.inputs);
        };
        assert_eq!(serde_json::to_value(record)?["keyed_on"], keyed_on);
        assert!(record.to_string().contains(text), "{addr}: {record}");
        assert_eq!(knobs.runs("hp"), runs, "{addr}");
    }
    Ok(())
}

/// On a cold machine whose remote holds the dependents, neither resolving them
/// nor keying what is above them runs the target. This holds for direct and
/// indirect dependents.
#[tokio::test(flavor = "multi_thread")]
async fn a_cold_hit_does_not_run_a_hashin_target() -> anyhow::Result<()> {
    let remote = hcore::fsutil::tempdir()?;
    let warm = hcore::fsutil::tempdir()?;
    write_pkg(warm.path(), BUILD);
    let warm_knobs = knobs(warm.path());
    let warm_engine = engine(warm.path(), &warm_knobs, Some(remote.path()))?;
    resolve(&warm_engine, "//pkg:top").await?;
    assert_eq!(warm_knobs.runs("hp"), 1);

    let cold = hcore::fsutil::tempdir()?;
    write_pkg(cold.path(), BUILD);
    let cold_knobs = knobs(cold.path());
    let cold_engine = engine(cold.path(), &cold_knobs, Some(remote.path()))?;
    resolve(&cold_engine, "//pkg:mid").await?;
    resolve(&cold_engine, "//pkg:top").await?;
    assert_eq!(cold_knobs.runs("hp"), 0, "a remote hit ran it");

    // Known through the cached `mid`, though only `mid` was keyed over it.
    let (hashin, realize) = key(&cold_engine, "//pkg:top").await?;
    assert_eq!(realize, ["//pkg:hp"]);
    assert_eq!(hashin, key(&warm_engine, "//pkg:top").await?.0);
    Ok(())
}

/// `remote` and `key_on` are independent. A target keyed on its inputs whose
/// files are shared is not run by a cold machine: not to key a dependent that
/// is a hit, and not for one that misses, which gets the files instead.
#[tokio::test(flavor = "multi_thread")]
async fn an_inputs_target_still_shares_its_files() -> anyhow::Result<()> {
    let (store, remote) = (hcore::fsutil::tempdir()?, hcore::fsutil::tempdir()?);
    let ran = store.path().join("ran");
    let build = r#"
target(name = "tool", driver = "bash", out = "tool.txt", cache = {"key_on": "inputs"},
       run = "echo x >> @RAN@; echo tool > $OUT")
target(name = "hit", driver = "bash", deps = {"in": [":tool"]}, out = "h.txt",
       run = "cat $SRC_IN > $OUT")
target(name = "miss", driver = "bash", deps = {"in": [":tool"]}, out = "m.txt",
       run = "test \"$(cat $SRC_IN)\" = tool && echo miss > $OUT")
"#
    .replace("@RAN@", &ran.display().to_string());
    let runs = || std::fs::read_to_string(&ran).map(|s| s.lines().count());

    let warm = hcore::fsutil::tempdir()?;
    write_pkg(warm.path(), &build);
    let engine_at = |root: &Path| engine(root, &knobs(root), Some(remote.path()));
    let warm_engine = engine_at(warm.path())?;
    resolve(&warm_engine, "//pkg:hit").await?;
    assert_eq!(runs()?, 1);

    let cold = hcore::fsutil::tempdir()?;
    write_pkg(cold.path(), &build);
    let cold_engine = engine_at(cold.path())?;
    assert_eq!(
        key(&cold_engine, "//pkg:hit").await?,
        key(&warm_engine, "//pkg:hit").await?
    );
    resolve(&cold_engine, "//pkg:hit").await?;
    let res = files(&cold_engine, "//pkg:miss", ResultOptions::default()).await?;
    assert_eq!(res, Ok(()));
    assert_eq!(runs()?, 1, "the files were on the remote cache");
    Ok(())
}

/// Targets built with `hp` whose runs work only where its host path is, as a
/// binary linked against a store path does: each checks for `@STORE@/path`.
/// `hp` blocks, once started, while `@STORE@/slow` exists.
const REALIZE: &str = r#"
target(name = "hp", driver = "hostpaths", out = "o.txt", cache = {"remote": False, "key_on": "inputs"},
       run = "touch @STORE@/started; while [ -e @STORE@/slow ]; do sleep 0.05; done; echo $RANDOM$RANDOM > $OUT")
target(name = "mid", driver = "bash", deps = {"in": ["//pkg:hp"]}, out = "m.txt", labels = ["mids"],
       run = "test -e @STORE@/path || exit 7; echo mid > $OUT")
target(name = "mid2", driver = "bash", deps = {"in": ["//pkg:hp"]}, out = "m2.txt", labels = ["mids"],
       run = "test -e @STORE@/path || exit 7; echo mid2 > $OUT")
target(name = "both", driver = "bash", deps = {"in": ["//pkg:mid", "//pkg:mid2"]}, out = "b.txt",
       run = "cat $SRC_IN > $OUT")
target(name = "test", driver = "bash", deps = {"in": ["//pkg:mid"]}, out = "t.txt",
       run = "test -e @STORE@/path || exit 7; cat $SRC_IN > $OUT")
target(name = "g", driver = "group", deps = ["//pkg:hp"])
target(name = "forced", driver = "group", deps = ["//pkg:test"])
target(name = "of_mids", driver = "group", deps = ["//pkg:mid", "//pkg:mid2"], labels = ["grouped"])
target(name = "of_group", driver = "group", deps = ["//pkg:of_mids", "//pkg:test"], labels = ["grouped"])
target(name = "through_group", driver = "bash", deps = {"in": ["//pkg:g"]}, out = "o.txt",
       run = "echo a > $OUT")
target(name = "through_hash", driver = "bash", hash_deps = ["//pkg:hp"], out = "o.txt",
       run = "test -e @STORE@/path || exit 7; echo b > $OUT")
target(name = "uncached", driver = "bash", hash_deps = ["//pkg:hp"], out = "o.txt", cache = False,
       run = "test -e @STORE@/path || exit 7; echo u > $OUT")
target(name = "through_read", driver = "bash", out = "o.txt",
       run = "test -n '${read://pkg:hp}' && echo c > $OUT")
target(name = "runner", driver = "bash", deps = {"in": ["//pkg:hp"]}, out = "runner.json",
       run = """echo '{"version": 1, "fingerprint": "fp", "runner": "wrap", "config": {"env": {"XR": "wrapped"}}}' > $OUT""")
target(name = "through_runner", driver = "bash", runner = "//pkg:runner", out = "o.txt",
       run = "test -e @STORE@/path || exit 7; echo $XR > $OUT")
target(name = "support", driver = "bash", deps = {"in": ["//pkg:hp"]}, support_files = ["s.txt"],
       run = "echo support > s.txt")
target(name = "stages_support", driver = "bash", runtime_deps = ["//pkg:support"], out = "o.txt",
       cache = False, run = "test -e @STORE@/path || exit 7; cat s.txt > $OUT")
target(name = "fetch", driver = "bash", deps = {"in": ["//pkg:mid"]}, cache = False,
       out = {"credential": "cred.json"},
       run = "test -e @STORE@/path || exit 7; printf '{\"token\":\"t\"}' > $OUT_CREDENTIAL")
target(name = "cred", driver = "auth.credential", sources = ["//pkg:fetch"], ttl = "1h",
       present = {"env": {"T": "${token}"}})
target(name = "fetch_hash", driver = "bash", hash_deps = ["//pkg:mid"], cache = False,
       out = {"credential": "cred.json"},
       run = "test -e @STORE@/path || exit 7; printf '{\"token\":\"t\"}' > $OUT_CREDENTIAL")
target(name = "cred_hash", driver = "auth.credential", sources = ["//pkg:fetch_hash"], ttl = "1h",
       present = {"env": {"T": "${token}"}})
target(name = "cli_tool", driver = "bash", out = "cli_tool", transitive = {"tools": ["//pkg:support"]},
       run = """cat > $OUT <<'EOF'
#!/bin/sh
test -e @STORE@/path || exit 7
echo '{"t":"t"}'
EOF
chmod +x $OUT""")
target(name = "cli_dep", driver = "bash", out = "cli_dep", transitive = {"deps": ["//pkg:support"]},
       run = """cat > $OUT <<'EOF'
#!/bin/sh
test -e @STORE@/path || exit 7
echo '{"t":"t"}'
EOF
chmod +x $OUT""")
target(name = "cred_tool", driver = "auth.credential", ttl = "1h", present = {"env": {"T": "${token}"}},
       sources = [heph.auth.exec(["cli_tool"], fields = {"token": "t"}, tools = ["//pkg:cli_tool"])])
target(name = "cred_dep", driver = "auth.credential", ttl = "1h", present = {"env": {"T": "${token}"}},
       sources = [heph.auth.exec(["cli_dep"], fields = {"token": "t"}, tools = ["//pkg:cli_dep"])])
target(name = "support_hash", driver = "bash", hash_deps = ["//pkg:hp"], support_files = ["sh.txt"],
       run = "test -e @STORE@/path || exit 7; echo support > sh.txt")
target(name = "local", driver = "bash", out = "l.txt", cache = {"remote": False, "key_on": "inputs"}, run = "echo l > $OUT")
target(name = "over_local", driver = "bash", deps = {"in": ["//pkg:local"]}, out = "ol.txt",
       run = "cat $SRC_IN > $OUT")
target(name = "hp_ab", driver = "hostpaths", out = {"a": "a.txt", "b": "b.txt"},
       cache = {"remote": False, "key_on": "inputs"}, run = "echo a > $OUT_A; echo b > $OUT_B")
target(name = "by_group", driver = "bash", deps = {"in": ["//pkg:hp_ab|a"]}, out = "o.txt",
       run = "test -e a.txt && test ! -e b.txt && echo x > $OUT")
target(name = "hp_tool", driver = "hostpaths", out = "hp_tool", cache = {"remote": False, "key_on": "inputs"},
       run = "printf '#!/bin/sh\necho tool\n' > $OUT; chmod +x $OUT")
target(name = "tools", driver = "group", deps = ["//pkg:hp_tool"])
target(name = "by_tool", driver = "bash", tools = ["//pkg:tools"], out = "o.txt",
       run = "hp_tool > $OUT")
target(name = "ep_dep", driver = "bash", entrypoint = True, deps = {"in": ["//pkg:mid"]},
       run = "test -e @STORE@/path || exit 7")
target(name = "ep_support", driver = "bash", entrypoint = True, deps = {"in": ["//pkg:support"]},
       run = "test -e @STORE@/path || exit 7")
target(name = "ep_hash", driver = "bash", entrypoint = True, hash_deps = ["//pkg:mid"],
       run = "test -e @STORE@/path || exit 7")
target(name = "ep_hash_support", driver = "bash", entrypoint = True, hash_deps = ["//pkg:support"],
       run = "test -e @STORE@/path || exit 7")
target(name = "broken", driver = "bash", out = "o.txt", run = "exit 1")
target(name = "over_broken", driver = "bash", deps = {"in": ["//pkg:broken"]}, out = "ob.txt",
       run = "echo ob > $OUT")
target(name = "cli_x", driver = "bash", out = "cli_x", hash_deps = ["//pkg:hp"], support_files = ["x.txt"],
       run = """echo x > x.txt; cat > $OUT <<'EOF'
#!/bin/sh
test -e @STORE@/path || exit 7
echo '{"t":"t"}'
EOF
chmod +x $OUT""")
target(name = "named", driver = "group", deps = {"x": ["//pkg:cli_x"], "y": ["//pkg:over_broken"]})
target(name = "cred_named", driver = "auth.credential", ttl = "1h", present = {"env": {"T": "${token}"}},
       sources = [heph.auth.exec(["cli_x"], fields = {"token": "t"}, tools = ["//pkg:named|x"])])
target(name = "abc", driver = "bash", deps = {"in": ["//pkg:hp"]},
       out = {"a": "a.txt", "b": "b.txt", "c": "c.txt"},
       run = """touch @STORE@/abc_started; sleep 0.5
cat @STORE@/abc > $OUT_A; cat @STORE@/abc > $OUT_B; cat @STORE@/abc > $OUT_C""")
target(name = "copied", driver = "bash", deps = {"in": ["//pkg:hp"]}, out = "gen.txt",
       codegen = "copy", run = "echo generated > $OUT")
target(name = "upper", driver = "bash", deps = {"in": ["//pkg:hp"], "src": [file("src.txt")]},
       out = "src.txt", codegen = "in_place",
       run = "up=$(tr a-z A-Z < src.txt); printf '%s' \"$up\" > $OUT")
"#;

/// Machines that share a remote cache and, so that their keys agree, the path
/// of the "store" `hp` writes to. One machine is in use at a time.
struct Fleet {
    store: tempfile::TempDir,
    remote: hcore::fsutil::TempDir,
}

struct Machine {
    root: hcore::fsutil::TempDir,
    knobs: Arc<Knobs>,
    engine: Arc<Engine>,
}

impl Fleet {
    fn new() -> anyhow::Result<Self> {
        Ok(Self {
            store: tempfile::tempdir()?,
            remote: hcore::fsutil::tempdir()?,
        })
    }

    /// A machine with nothing local, its store included, and `src` in
    /// `pkg/src.txt`.
    fn machine(&self, src: &str) -> anyhow::Result<Machine> {
        for f in ["path", "started"] {
            if self.store.path().join(f).exists() {
                std::fs::remove_file(self.store.path().join(f))?;
            }
        }
        let root = hcore::fsutil::tempdir()?;
        let build = REALIZE.replace("@STORE@", &self.store.path().display().to_string());
        write_pkg(root.path(), &build);
        std::fs::write(root.path().join("pkg/src.txt"), src)?;
        let knobs = Knobs::new(vec![self.store.path().join("path")]);
        let engine = engine(root.path(), &knobs, Some(self.remote.path()))?;
        Ok(Machine {
            root,
            knobs,
            engine,
        })
    }

    /// A cold machine whose remote holds what a warm one built of `addrs`.
    async fn cold(&self, src: &str, addrs: &[&str]) -> anyhow::Result<Machine> {
        let warm = self.machine(src)?;
        for addr in addrs {
            resolve(&warm.engine, addr).await?;
        }
        self.machine(src)
    }
}

impl Machine {
    fn runs(&self) -> usize {
        self.knobs.runs("hp")
    }

    /// Resolve `addr` for its files; what failed, if it did, by address.
    async fn files(
        &self,
        addr: &str,
        opts: ResultOptions,
    ) -> anyhow::Result<Result<(), Vec<String>>> {
        files(&self.engine, addr, opts).await
    }

    fn tree(&self, file: &str) -> anyhow::Result<String> {
        Ok(std::fs::read_to_string(
            self.root.path().join("pkg").join(file),
        )?)
    }
}

async fn files(
    engine: &Arc<Engine>,
    addr: &str,
    opts: ResultOptions,
) -> anyhow::Result<Result<(), Vec<String>>> {
    request(engine, addr, OutputMatcher::All, opts).await
}

async fn request(
    engine: &Arc<Engine>,
    addr: &str,
    outputs: OutputMatcher,
    opts: ResultOptions,
) -> anyhow::Result<Result<(), Vec<String>>> {
    let rs = engine.new_state();
    let addr = parse_addr(addr)?;
    let run = Arc::clone(engine).result_addr(rs.clone(), &addr, outputs, &opts);
    let res = tokio::time::timeout(std::time::Duration::from_secs(60), run).await?;
    let res = res.map(drop).map_err(|_marker| {
        let failures = rs.take_failures();
        failures.iter().map(|f| f.addr.format()).collect()
    });
    drain(rs).await;
    Ok(res)
}

/// A cold hit runs nothing, whichever kind of hashed input reaches the target.
#[tokio::test(flavor = "multi_thread")]
async fn a_cold_hit_runs_nothing_through_any_hashed_edge() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let addrs = [
        "//pkg:through_group",
        "//pkg:through_hash",
        "//pkg:through_read",
    ];
    let cold = fleet.cold("x", &addrs).await?;
    for addr in addrs {
        resolve(&cold.engine, addr).await?;
        assert_eq!(cold.runs(), 0, "{addr}");
    }
    // The hits are real: a request for their files realizes the target.
    for addr in addrs {
        assert_eq!(cold.files(addr, ResultOptions::default()).await?, Ok(()));
        assert_eq!(cold.runs(), 1, "{addr}");
    }
    Ok(())
}

/// A miss runs the `"inputs"` target first, and once for two consumers. The
/// same holds for a dep that is only hashed.
#[tokio::test(flavor = "multi_thread")]
async fn a_miss_realizes_first_and_once() -> anyhow::Result<()> {
    for addr in ["//pkg:both", "//pkg:through_hash"] {
        let m = Fleet::new()?;
        let m = m.machine("x")?;
        assert_eq!(m.files(addr, ResultOptions::default()).await?, Ok(()));
        assert_eq!(m.runs(), 1, "{addr}");
    }
    Ok(())
}

/// A test that is a miss uses a cached binary built with the `"inputs"` target.
/// The target runs before the test does.
#[tokio::test(flavor = "multi_thread")]
async fn a_cached_binary_used_by_a_missing_test_is_realized() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let cold = fleet.cold("x", &["//pkg:mid"]).await?;
    assert_eq!(
        cold.files("//pkg:test", ResultOptions::default()).await?,
        Ok(())
    );
    assert_eq!(cold.runs(), 1);
    Ok(())
}

/// A runner's closure counts as its consumer's. The consumer here has a runner
/// that was built with the `"inputs"` target. A cold hit of the consumer runs
/// nothing. A request for the consumer's files realizes the `"inputs"` target,
/// and so does a run of the consumer under the cached runner.
#[tokio::test(flavor = "multi_thread")]
async fn a_runners_closure_is_its_consumers() -> anyhow::Result<()> {
    let addr = "//pkg:through_runner";
    let fleet = Fleet::new()?;
    let hit = fleet.cold("x", &[addr]).await?;
    resolve(&hit.engine, addr).await?;
    assert_eq!(key(&hit.engine, addr).await?.1, ["//pkg:hp"]);
    assert_eq!(hit.runs(), 0, "a cold hit ran it");
    assert_eq!(hit.files(addr, ResultOptions::default()).await?, Ok(()));
    assert_eq!(hit.runs(), 1, "the hit's files");

    let fleet = Fleet::new()?;
    let miss = fleet.cold("x", &["//pkg:runner"]).await?;
    assert_eq!(miss.files(addr, ResultOptions::default()).await?, Ok(()));
    assert_eq!(miss.runs(), 1, "a miss under a cached runner");
    Ok(())
}

/// `r` is a runner keyed on its inputs; `c` names it, `via_group` a group of it.
const RUNNER: &str = r#"
target(name = "r", driver = "bash", out = "runner.json", cache = {"remote": False, "key_on": "inputs"},
       run = """echo '{"version": 1, "fingerprint": "fp", "runner": "wrap", "config": {}}' > $OUT""")
target(name = "g", driver = "group", deps = [":r"])
target(name = "c", driver = "bash", runner = ":r", out = "o.txt", run = "echo c > $OUT")
target(name = "via_group", driver = "bash", runner = ":g", out = "o.txt", run = "echo c > $OUT")
"#;

/// A runner keyed on its inputs is refused before anything runs, whether it is
/// named directly or through a group: its `fingerprint` would reach no
/// consumer's key. The refusal points at the consumer's `runner` option.
#[tokio::test(flavor = "multi_thread")]
async fn a_hashin_runner_is_refused() -> anyhow::Result<()> {
    let why = r#"has `cache.key_on = "inputs"`: its dependents are not keyed on its output, so they would not see its `fingerprint` change; set `"key_on": "output"` in `cache` on "//pkg:r""#;
    for (addr, at, runner) in [
        ("//pkg:c", "pkg/BUILD:5:", r#""//pkg:r""#),
        (
            "//pkg:via_group",
            "pkg/BUILD:6:",
            r#""//pkg:g" is a group of "//pkg:r", which"#,
        ),
    ] {
        let root = hcore::fsutil::tempdir()?;
        write_pkg(root.path(), RUNNER);
        let engine = engine(root.path(), &knobs(root.path()), None)?;
        let rs = engine.new_state();
        let res = Arc::clone(&engine)
            .result_addr(
                rs.clone(),
                &parse_addr(addr)?,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await;
        let err = match res {
            Ok(_) => anyhow::bail!("{addr} built under a runner keyed on its inputs"),
            Err(e) => format!("{e:#}"),
        };
        let failed: Vec<_> = rs.take_failures().iter().map(|f| f.addr.format()).collect();
        drain(rs).await;
        let want = format!("{addr}: runner {runner} {why}");
        assert!(err.contains(&want), "want\n  {want}\ngot\n  {err}");
        assert!(err.contains(at), "{addr}: not located at {at}\n  {err}");
        assert_eq!(failed, [addr]);
    }
    Ok(())
}

/// `@CACHE@` is `{"key_on": "inputs"}`, then `{"key_on": "output"}`.
const UNHASHED: &str = r#"
target(name = "lib", driver = "hostpaths", out = "l.txt", run = "echo l > $OUT",
       transitive = {"runtime_pass_env": ["HOME"]})
target(name = "keyed", driver = "hostpaths", out = "k.txt", run = "echo k > $OUT",
       transitive = {"pass_env": ["HOME"], "env": {"A": "b"}, "deps": [":plain"]})
target(name = "plain", driver = "hostpaths", out = "p.txt", run = "echo p > $OUT")
target(name = "g", driver = "group", deps = [":lib"])
target(name = "dep", driver = "hostpaths", deps = [":lib"], out = "o1.txt", run = "echo o > $OUT", cache = @CACHE@)
target(name = "tool", driver = "hostpaths", tools = [":lib"], out = "o2.txt", run = "echo o > $OUT", cache = @CACHE@)
target(name = "group", driver = "hostpaths", deps = [":g"], out = "o3.txt", run = "echo o > $OUT", cache = @CACHE@)
target(name = "read_run", driver = "hostpaths", out = "o4.txt",
       run = "echo ${runtime_read://pkg:plain} > $OUT", cache = @CACHE@)
target(name = "read_env", driver = "hostpaths", env = {"V": "${runtime_read://pkg:plain}"}, out = "o5.txt",
       run = "echo $V > $OUT", cache = @CACHE@)
target(name = "gen", driver = "hostpaths", codegen = "copy", out = "gen.txt", run = "echo o > $OUT", cache = @CACHE@)
target(name = "hashed", driver = "hostpaths", deps = [":keyed"], out = "o6.txt", run = "echo o > $OUT", cache = @CACHE@)
"#;

/// An "inputs" target is refused, before anything runs, if its run reads a value
/// that no key holds or if it has a codegen output. The driver and the origin of
/// the value make no difference. The refusal names the value, where it was
/// declared and what to write. With "output" each of these targets is accepted.
/// A `transitive` that is all hashed is accepted in both modes.
#[tokio::test(flavor = "multi_thread")]
async fn a_hashin_target_with_an_unhashed_value_is_refused() -> anyhow::Result<()> {
    const HOME: [&str; 2] = [
        "the `runtime_pass_env` variable `HOME` from the `transitive` of //pkg:lib:",
        "List `HOME` in `pass_env` there",
    ];
    let read = |field: &str| {
        [
            format!("`${{runtime_read://pkg:plain}}` in `{field}`:"),
            "Use `${read://…}`".to_owned(),
        ]
    };
    let rows = [
        ("//pkg:dep", HOME.map(str::to_owned).to_vec()),
        ("//pkg:tool", HOME.map(str::to_owned).to_vec()),
        ("//pkg:group", HOME.map(str::to_owned).to_vec()),
        ("//pkg:read_run", read("run").to_vec()),
        ("//pkg:read_env", read("env.V").to_vec()),
        ("//pkg:gen", vec!["it has a codegen output".to_owned()]),
        ("//pkg:hashed", vec![]),
    ];
    for hashin in [true, false] {
        let root = hcore::fsutil::tempdir()?;
        let cache = if hashin {
            r#"{"key_on": "inputs"}"#
        } else {
            r#"{"key_on": "output"}"#
        };
        write_pkg(root.path(), &UNHASHED.replace("@CACHE@", cache));
        let knobs = knobs(root.path());
        let engine = engine(root.path(), &knobs, None)?;
        for (addr, wants) in &rows {
            let rs = engine.new_state();
            let def = Arc::clone(&engine)
                .get_def(rs.clone(), &parse_addr(addr)?)
                .await;
            drain(rs).await;
            if !hashin || wants.is_empty() {
                def.map_err(|e| e.context(format!("{addr}, hashin: {hashin}")))?;
                continue;
            }
            let err = match def {
                Ok(_) => anyhow::bail!("{addr} was accepted"),
                Err(e) => format!("{e:#}"),
            };
            for want in wants {
                assert!(err.contains(want), "{addr}: want\n  {want}\ngot\n  {err}");
            }
            assert!(err.contains(addr), "{err}");
            // The same through a build, which must run nothing.
            let res = files(&engine, addr, ResultOptions::default()).await?;
            assert_eq!(res, Err(vec![(*addr).to_owned()]));
        }
        for name in [
            "lib", "plain", "dep", "tool", "group", "read_run", "read_env", "gen",
        ] {
            assert_eq!(knobs.runs(name), 0, "{name} ran");
        }
    }
    Ok(())
}

/// A cached dep staged for its support files alone selects no output, so its
/// result returns none and realizes nothing. The code that stages it realizes
/// instead. As a `runtime_deps` entry, the dep is in no hashed closure that the
/// consumer realizes itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_dep_staged_for_support_files_alone_is_realized() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let cold = fleet.cold("x", &["//pkg:support"]).await?;
    resolve(&cold.engine, "//pkg:support").await?;
    assert_eq!(cold.runs(), 0, "resolved for no files");
    let addr = "//pkg:stages_support";
    assert_eq!(cold.files(addr, ResultOptions::default()).await?, Ok(()));
    assert_eq!(cold.runs(), 1);
    Ok(())
}

/// A credential's producer reads a cached target built with the `"inputs"`
/// target. The `"inputs"` target runs before the producer does, whether the
/// producer stages the cached target or only hashes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_credential_producer_realizes_before_it_runs() -> anyhow::Result<()> {
    for cred in ["//pkg:cred", "//pkg:cred_hash"] {
        acquires_realized(cred, &["//pkg:mid"]).await?;
    }
    Ok(())
}

/// Acquires `cred` on a cold machine whose remote holds `cached`: its command
/// finds the store path, so `hp` ran before it.
async fn acquires_realized(cred: &str, cached: &[&str]) -> anyhow::Result<()> {
    use heph::engine::credential::Chain;
    let fleet = Fleet::new()?;
    let cold = fleet.cold("x", cached).await?;
    let rs = cold.engine.new_state();
    let (addr, chain) = (parse_addr(cred)?, Chain::root());
    let got = tokio::time::timeout(
        std::time::Duration::from_secs(60),
        cold.engine.acquire_credential(&rs, &addr, &chain),
    )
    .await?
    .map_err(|e| e.context(cred.to_owned()))?;
    drain(rs).await;
    let token = got.material.fields.get("token").context("no token")?;
    assert_eq!(token, "t", "{cred}");
    assert_eq!(cold.runs(), 1, "{cred}");
    Ok(())
}

/// A credential's tool passes a cached target of support files alone to its
/// command, as a tool or as a runtime dep. The target selects no output, so its
/// result realizes nothing. The code that stages it for the command realizes
/// instead.
#[tokio::test(flavor = "multi_thread")]
async fn a_credentials_support_only_tool_or_dep_is_realized() -> anyhow::Result<()> {
    for kind in ["tool", "dep"] {
        let tool = format!("//pkg:cli_{kind}");
        let cached = [tool.as_str(), "//pkg:support"];
        acquires_realized(&format!("//pkg:cred_{kind}"), &cached).await?;
    }
    Ok(())
}

/// One member of a group taken as a credential's tool: a member it leaves out
/// is not asked for its key, so a broken one does not fail the credential.
#[tokio::test(flavor = "multi_thread")]
async fn a_credentials_tool_ignores_a_groups_other_members() -> anyhow::Result<()> {
    acquires_realized("//pkg:cred_named", &["//pkg:cli_x"]).await
}

/// Covers one output group of an "inputs" target, and an "inputs" target that is
/// a tool through a group. Each is tested on a cold hit, on a request for files,
/// and on a miss.
#[tokio::test(flavor = "multi_thread")]
async fn a_selected_group_and_a_grouped_tool_are_realized() -> anyhow::Result<()> {
    for (addr, name) in [("//pkg:by_group", "hp_ab"), ("//pkg:by_tool", "hp_tool")] {
        let fleet = Fleet::new()?;
        let miss = fleet.machine("x")?;
        assert_eq!(miss.files(addr, ResultOptions::default()).await?, Ok(()));
        assert_eq!(miss.knobs.runs(name), 1, "{addr}: a miss");
        let hit = fleet.machine("x")?;
        resolve(&hit.engine, addr).await?;
        assert_eq!(hit.knobs.runs(name), 0, "{addr}: a cold hit");
        assert_eq!(hit.files(addr, ResultOptions::default()).await?, Ok(()));
        assert_eq!(hit.knobs.runs(name), 1, "{addr}: its files");
    }
    Ok(())
}

/// The target's files never reach the remote, and its dependents' files do.
/// `local` declares no host path, because a host path would keep it off the
/// remote whatever its mode.
#[tokio::test(flavor = "multi_thread")]
async fn the_remote_holds_nothing_of_a_hashin_target() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let m = fleet.machine("x")?;
    let addr = "//pkg:over_local";
    assert_eq!(m.files(addr, ResultOptions::default()).await?, Ok(()));
    // `<package>/<name>/<hashin>/<object>`.
    let held = std::fs::read_dir(fleet.remote.path().join("pkg"))?
        .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
        .collect::<anyhow::Result<Vec<_>>>()?;
    assert_eq!(held, ["over_local"]);
    Ok(())
}

/// The target's host path is gone while its consumer is cached. Nothing detects
/// this until the consumer's files are asked for, which runs the target again.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_host_path_behind_a_cached_consumer_reruns() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let m = fleet.machine("x")?;
    let files = || m.files("//pkg:mid", ResultOptions::default());
    assert_eq!(files().await?, Ok(()));
    let path = fleet.store.path().join("path");
    std::fs::remove_file(&path)?;
    resolve(&m.engine, "//pkg:mid").await?;
    assert_eq!(m.runs(), 1, "no files asked for");
    assert_eq!(files().await?, Ok(()));
    assert_eq!(m.runs(), 2);
    assert!(path.exists());
    Ok(())
}

/// Two hits of one request, and one hit of another process on the same home, all
/// wait for the same `"inputs"` target. It runs once.
#[tokio::test(flavor = "multi_thread")]
async fn hits_realizing_at_once_run_it_once() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let cold = fleet.cold("x", &["//pkg:mid", "//pkg:mid2"]).await?;
    let other = engine(cold.root.path(), &cold.knobs, Some(fleet.remote.path()))?;
    let rs = cold.engine.new_state();
    let (mid, mid2) = (parse_addr("//pkg:mid")?, parse_addr("//pkg:mid2")?);
    let opts = ResultOptions::default();
    let hit = |addr| {
        let engine = Arc::clone(&cold.engine);
        engine.result_addr(rs.clone(), addr, OutputMatcher::All, &opts)
    };
    let all = async {
        tokio::join!(
            hit(&mid),
            hit(&mid2),
            files(&other, "//pkg:mid", ResultOptions::default()),
        )
    };
    let (a, b, c) = while_hp_runs(fleet.store.path(), all, async { Ok(()) }).await?;
    a?;
    b?;
    assert_eq!(c?, Ok(()));
    drain(rs).await;
    assert_eq!(cold.runs(), 1);
    Ok(())
}

/// The remote lost the bytes of a target of support files alone, but kept its
/// manifest. The target is built again, although the caller asked for no output.
/// The `"inputs"` targets that its key was made from run first.
#[tokio::test(flavor = "multi_thread")]
async fn lost_support_files_are_rebuilt_after_realizing() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let cold = fleet.cold("x", &["//pkg:support_hash"]).await?;
    let mut removed = 0;
    for revision in std::fs::read_dir(fleet.remote.path().join("pkg/support_hash"))? {
        for object in std::fs::read_dir(revision?.path())? {
            let object = object?;
            if !object.file_name().to_string_lossy().contains("manifest") {
                std::fs::remove_file(object.path())?;
                removed += 1;
            }
        }
    }
    assert_eq!(removed, 1, "the support file's bytes");
    resolve(&cold.engine, "//pkg:support_hash").await?;
    assert_eq!(cold.runs(), 1);
    Ok(())
}

/// An entrypoint runs in the caller's environment and has no key. Its cached
/// deps were built with the `"inputs"` target, which must run first. The deps
/// are staged or only hashed, and have outputs or support files alone.
#[tokio::test(flavor = "multi_thread")]
async fn an_entrypoint_realizes_before_it_runs() -> anyhow::Result<()> {
    use heph::engine::{InvokeOutcome, InvokeRequest};
    for name in ["ep_dep", "ep_support", "ep_hash", "ep_hash_support"] {
        let fleet = Fleet::new()?;
        let cold = fleet.cold("x", &["//pkg:mid", "//pkg:support"]).await?;
        let env = vec![("PATH".into(), "/usr/bin:/bin".into())];
        let addr = parse_addr(&format!("//pkg:{name}"))?;
        let req = InvokeRequest::new(addr, cold.root.path(), env);
        let run = Arc::clone(&cold.engine).invoke(cold.engine.new_state(), req);
        let res = tokio::time::timeout(std::time::Duration::from_secs(60), run).await??;
        let InvokeOutcome::Exited(exit) = res else {
            panic!("{name}: {res:?}")
        };
        assert_eq!(exit, hcore::process::Exit::Code(0), "{name}");
        assert_eq!(cold.runs(), 1, "{name}");
    }
    Ok(())
}

/// `r` passes two host variables through at each spawn; `r_ok` none.
const RUNNER_ENV: &str = r#"
target(name = "r", driver = "bash", out = "runner.json",
       run = """echo '{"version": 1, "fingerprint": "fp", "runner": "wrap", "config": {"runtime_pass_env": ["XR_A", "XR_B"]}}' > $OUT""")
target(name = "r_ok", driver = "bash", out = "runner.json",
       run = """echo '{"version": 1, "fingerprint": "fp", "runner": "wrap", "config": {}}' > $OUT""")
target(name = "own", driver = "hostpaths", runner = ":r", out = "o.txt", run = "echo o > $OUT",
       cache = {"remote": False, "key_on": "inputs"})
target(name = "default", driver = "hostpaths", out = "o.txt", run = "echo o > $OUT",
       cache = {"remote": False, "key_on": "inputs"})
target(name = "ok", driver = "hostpaths", runner = ":r_ok", out = "o.txt", run = "echo o > $OUT",
       cache = {"remote": False, "key_on": "inputs"})
target(name = "plain", driver = "hostpaths", runner = ":r", out = "o.txt", run = "echo o > $OUT",
       cache = {"remote": False})
"#;

/// A runner that passes host variables through gives the run values that no hash
/// holds. So an "inputs" target under it is refused before it starts, whether
/// the target or the driver's `runner:` option names the runner.
#[tokio::test(flavor = "multi_thread")]
async fn a_runner_passing_host_variables_is_refused() -> anyhow::Result<()> {
    let root = hcore::fsutil::tempdir()?;
    write_pkg(root.path(), RUNNER_ENV);
    let knobs = knobs(root.path());
    knobs.set_runner("//pkg:r");
    let engine = engine(root.path(), &knobs, None)?;
    for (name, refused) in [
        ("own", true),
        ("default", true),
        ("ok", false),
        ("plain", false),
    ] {
        let addr = format!("//pkg:{name}");
        let rs = engine.new_state();
        let res = Arc::clone(&engine)
            .result_addr(
                rs.clone(),
                &parse_addr(&addr)?,
                OutputMatcher::All,
                &ResultOptions::default(),
            )
            .await
            .map(drop);
        let failures = rs.take_failures();
        drain(rs).await;
        let why = failures.first().map(|f| crate::common::failure_text(f));
        assert_eq!(res.is_err(), refused, "{addr}: {why:?}");
        assert_eq!(knobs.runs(name), usize::from(!refused), "{addr}: runs");
        if !refused {
            continue;
        }
        let [failure] = failures.as_slice() else {
            panic!("{addr}: want one failure, got {}", failures.len())
        };
        assert_eq!(failure.addr.format(), addr);
        let why = crate::common::failure_text(failure);
        let why = format!("{why:#}");
        for part in [
            addr.as_str(),
            "the runner //pkg:r,",
            "`XR_A`, `XR_B`",
            "Drop them",
            r#"`"key_on": "output"` in `cache`"#,
        ] {
            assert!(why.contains(part), "{addr}: missing {part}\n{why}");
        }
    }
    Ok(())
}

/// `cache.key_on` is not in a target's key, so a target built with "output"
/// under such a runner is a local hit after its `key_on` changes to "inputs". It
/// is still refused before a dependent runs over it, and the error blames it.
#[tokio::test(flavor = "multi_thread")]
async fn a_hit_older_than_hashin_is_refused_under_such_a_runner() -> anyhow::Result<()> {
    let root = hcore::fsutil::tempdir()?;
    let knobs = knobs(root.path());
    let build = |key_on: &str| {
        format!(
            r#"{RUNNER_ENV}
target(name = "x", driver = "hostpaths", runner = ":r", out = "o.txt", run = "echo o > $OUT",
       cache = {{"remote": False, "key_on": "{key_on}"}})
target(name = "dep", driver = "hostpaths", deps = {{"in": [":x"]}}, out = "d.txt",
       run = "cat $SRC_IN > $OUT")
"#
        )
    };
    write_pkg(root.path(), &build("output"));
    resolve(&engine(root.path(), &knobs, None)?, "//pkg:x").await?;
    assert_eq!(knobs.runs("x"), 1);

    write_pkg(root.path(), &build("inputs"));
    let engine = engine(root.path(), &knobs, None)?;
    // This is the entry of the "output" build: nothing runs, so nothing is refused.
    resolve(&engine, "//pkg:x").await?;
    assert_eq!(knobs.runs("x"), 1, "want a local hit");

    let rs = engine.new_state();
    let dep = parse_addr("//pkg:dep")?;
    let opts = ResultOptions::default();
    let run = Arc::clone(&engine).result_addr(rs.clone(), &dep, OutputMatcher::All, &opts);
    let res = run.await.map(drop);
    let failures = rs.take_failures();
    drain(rs).await;
    assert_eq!(knobs.runs("dep"), 0, "the dependent ran");
    assert!(res.is_err(), "the dependent was accepted");
    let [failure] = failures.as_slice() else {
        panic!("want one failure, got {}", failures.len())
    };
    assert_eq!(failure.addr.format(), "//pkg:x");
    let why = crate::common::failure_text(failure);
    assert!(why.contains("the runner //pkg:r,"), "{why}");
    assert_eq!(knobs.runs("x"), 1);
    Ok(())
}

/// The debug log says why an "inputs" target runs: which target needs it, here
/// one that only reads it through a cached dep.
#[tokio::test]
async fn realizing_says_which_target_needs_it() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let cold = fleet.cold("x", &["//pkg:mid"]).await?;
    let debug = tracing_subscriber::filter::LevelFilter::DEBUG;
    let run = cold.files("//pkg:test", ResultOptions::default());
    let (res, log) = crate::codegen_index_write::capture_logs(debug, run).await;
    assert_eq!(res?, Ok(()));
    let why: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("keyed on without running it"))
        .collect();
    let [line] = why.as_slice() else {
        panic!("want one line, got {why:?}")
    };
    assert!(line.contains("addr=//pkg:hp"), "{line}");
    assert!(line.contains("needed_by=//pkg:test"), "{line}");
    Ok(())
}

/// A hit that is asked for no files runs nothing. A hit that is asked for its
/// files realizes the `"inputs"` target.
#[tokio::test(flavor = "multi_thread")]
async fn only_files_realize() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let cold = fleet.cold("x", &["//pkg:mid"]).await?;
    resolve(&cold.engine, "//pkg:mid").await?;
    assert_eq!(cold.runs(), 0);
    assert_eq!(
        cold.files("//pkg:mid", ResultOptions::default()).await?,
        Ok(())
    );
    assert_eq!(cold.runs(), 1);
    Ok(())
}

/// A forced consumer, named or through a transparent group, realizes before it
/// takes its lock. If it realized under the lock, it could deadlock with a
/// second engine that does the same on one home.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_run_realizes_and_does_not_deadlock() -> anyhow::Result<()> {
    for addr in ["//pkg:test", "//pkg:forced"] {
        let fleet = Fleet::new()?;
        let cold = fleet.cold("x", &["//pkg:test"]).await?;
        let other = engine(cold.root.path(), &cold.knobs, Some(fleet.remote.path()))?;
        let force = || ResultOptions {
            force: true,
            ..Default::default()
        };
        let (a, b) = tokio::join!(
            request(&cold.engine, addr, OutputMatcher::None, force()),
            request(&other, addr, OutputMatcher::None, force()),
        );
        assert_eq!((a?, b?), (Ok(()), Ok(())), "{addr}");
        assert_eq!(cold.runs(), 1, "{addr}: the second engine finds it cached");
    }
    Ok(())
}

/// Some runs start whatever the cache holds: a target with no cache, a forced
/// target that the remote holds, and a `--shell`. Each realizes first. Each only
/// hashes the `"inputs"` target, so staging inputs would not run it.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_no_cache_serves_realizes_first() -> anyhow::Result<()> {
    use heph::engine::{InteractiveInner, InteractiveWrapper};
    // Types what the target's command does, which a shell does not run.
    let typing = |store: &Path| -> InteractiveWrapper {
        let typed = format!(
            "test -e {}/path || exit 7\necho b > \"$OUT\"\nexit 0\n",
            store.display()
        );
        Arc::new(move |inner: InteractiveInner| {
            let typed = typed.clone();
            Box::pin(async move {
                let mut typed = typed.as_bytes();
                let (mut out, mut err) = (tokio::io::sink(), tokio::io::sink());
                inner(Some(&mut typed), Some(&mut out), Some(&mut err), None)
                    .await
                    .map(|_| heph::engine::TerminalUse::default())
            })
        })
    };
    for (addr, force, shell) in [
        ("//pkg:uncached", false, false),
        ("//pkg:through_hash", true, false),
        ("//pkg:through_hash", false, true),
    ] {
        let case = format!("{addr} force={force} shell={shell}");
        let fleet = Fleet::new()?;
        let cold = fleet.cold("x", &["//pkg:through_hash"]).await?;
        let opts = ResultOptions {
            force,
            shell,
            interactive: shell.then(|| typing(fleet.store.path())),
            ..Default::default()
        };
        assert_eq!(cold.files(addr, opts).await?, Ok(()), "{case}");
        assert_eq!(cold.runs(), 1, "{case}");
    }
    Ok(())
}

/// A `copy` write-back does not run the `"inputs"` target.
#[tokio::test(flavor = "multi_thread")]
async fn a_copy_write_back_does_not_realize() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let cold = fleet.cold("x", &["//pkg:copied"]).await?;
    resolve(&cold.engine, "//pkg:copied").await?;
    assert_eq!(cold.tree("gen.txt")?, "generated\n");
    assert_eq!(cold.runs(), 0);
    Ok(())
}

/// An `in_place` write-back runs the `"inputs"` target only when it would change
/// a file. A frozen run runs the target before it reports a difference. A `copy`
/// output is written without running it, on a frozen run too.
#[tokio::test(flavor = "multi_thread")]
async fn an_in_place_write_back_realizes_before_a_change() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let settled = fleet.cold("ABC", &["//pkg:upper"]).await?;
    resolve(&settled.engine, "//pkg:upper").await?;
    assert_eq!(settled.runs(), 0, "nothing to change");

    let changing = fleet.cold("abc", &["//pkg:upper"]).await?;
    resolve(&changing.engine, "//pkg:upper").await?;
    assert_eq!(changing.tree("src.txt")?, "ABC");
    assert_eq!(changing.runs(), 1);

    let frozen = || ResultOptions {
        frozen: true,
        ..Default::default()
    };
    let cold = fleet.cold("abc", &["//pkg:upper"]).await?;
    let res = request(&cold.engine, "//pkg:upper", OutputMatcher::None, frozen()).await?;
    assert_eq!(res, Err(vec!["//pkg:upper".to_owned()]), "a difference");
    assert_eq!((cold.runs(), cold.tree("src.txt")?), (1, "abc".to_owned()));
    let cold = fleet.cold("x", &["//pkg:copied"]).await?;
    let res = request(&cold.engine, "//pkg:copied", OutputMatcher::None, frozen()).await?;
    assert_eq!((res, cold.runs()), (Ok(()), 0));
    assert_eq!(cold.tree("gen.txt")?, "generated\n");
    let cold = fleet.cold("ABC", &["//pkg:upper"]).await?;
    let res = request(&cold.engine, "//pkg:upper", OutputMatcher::None, frozen()).await?;
    assert_eq!((res, cold.runs()), (Ok(()), 0));
    Ok(())
}

/// `heph run` of the targets labelled `label`: how many resolved, else what
/// failed, by address.
async fn labelled(engine: &Arc<Engine>, label: &str) -> anyhow::Result<Result<usize, Vec<String>>> {
    let rs = engine.new_state();
    let matcher = Matcher::Label(label.to_owned());
    let opts = ResultOptions::default();
    let run = Arc::clone(engine).result(rs.clone(), &matcher, OutputMatcher::None, &opts);
    let res = tokio::time::timeout(std::time::Duration::from_secs(60), run).await?;
    let failures = rs.take_failures();
    drain(rs).await;
    Ok(match failures.is_empty() {
        true => Ok(res?.ok.len()),
        false => Err(failures.iter().map(|f| f.addr.format()).collect()),
    })
}

/// A pattern matches a group, nested or not, that holds a cached dependent. The
/// dependent is a hit that runs nothing, as when the pattern matches it
/// directly. Naming the group asks for its files, so it runs the `"inputs"`
/// target they were built with.
#[tokio::test(flavor = "multi_thread")]
async fn a_cold_hit_in_a_matched_group_runs_nothing() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let warm = ["//pkg:mid", "//pkg:mid2", "//pkg:test"];
    let cold = fleet.cold("x", &warm).await?;
    assert_eq!(labelled(&cold.engine, "grouped").await?, Ok(2));
    assert_eq!(cold.runs(), 0, "a matched group ran it");
    let named = cold.files("//pkg:of_group", ResultOptions::default());
    assert_eq!(named.await?, Ok(()));
    assert_eq!(cold.runs(), 1);
    Ok(())
}

/// A broken `"inputs"` target fails only what has to run, and the error blames
/// that target.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_one_fails_only_a_miss() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let cold = fleet.cold("x", &["//pkg:mid"]).await?;
    cold.knobs.set_fail(true);
    resolve(&cold.engine, "//pkg:mid").await?;
    assert_eq!(cold.runs(), 0);
    assert_eq!(
        cold.files("//pkg:test", ResultOptions::default()).await?,
        Err(vec!["//pkg:hp".to_owned()])
    );
    Ok(())
}

/// A pattern matches dependents that are all on the remote. Each is a hit, and
/// the `"inputs"` target they were built with does not run. A second selection
/// is served from the local cache.
#[tokio::test(flavor = "multi_thread")]
async fn a_cold_hit_by_pattern_runs_nothing() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let cold = fleet.cold("x", &["//pkg:mid", "//pkg:mid2"]).await?;
    for pass in ["cold", "warm"] {
        assert_eq!(labelled(&cold.engine, "mids").await?, Ok(2), "{pass}");
        assert_eq!(cold.runs(), 0, "{pass}");
    }
    // The hits are real: their files need it.
    let files = cold.files("//pkg:mid2", ResultOptions::default());
    assert_eq!(files.await?, Ok(()));
    assert_eq!(cold.runs(), 1);
    Ok(())
}

/// When an `"inputs"` target runs again and writes another output, its
/// dependents stay cached. With `"output"` they are built again.
#[tokio::test(flavor = "multi_thread")]
async fn a_changed_output_leaves_dependents_cached() -> anyhow::Result<()> {
    // Under the counting driver, whose targets may not upload their files.
    let inputs = BUILD
        .replace("driver = \"bash\"", "driver = \"hostpaths\"")
        .replace("\"m.txt\"", "\"m.txt\", cache = {\"remote\": False}");
    let output = inputs.replace("\"inputs\"", "\"output\"");
    for (build, reruns) in [(inputs, 0), (output, 1)] {
        let root = hcore::fsutil::tempdir()?;
        write_pkg(root.path(), &build);
        let knobs = knobs(root.path());
        let engine = engine(root.path(), &knobs, None)?;
        assert_eq!(
            files(&engine, "//pkg:mid", ResultOptions::default()).await?,
            Ok(())
        );
        let forced = ResultOptions {
            force: true,
            ..Default::default()
        };
        assert_eq!(files(&engine, "//pkg:hp", forced).await?, Ok(()));
        assert_eq!(knobs.runs("hp"), 2);
        assert_eq!(
            files(&engine, "//pkg:mid", ResultOptions::default()).await?,
            Ok(())
        );
        assert_eq!((knobs.runs("hp"), knobs.runs("mid")), (2, 1 + reruns));
    }
    Ok(())
}

/// The text that `addr` makes, on a request of its own.
async fn text(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<String> {
    let rs = engine.new_state();
    let text = {
        let addr = parse_addr(addr)?;
        let opts = ResultOptions::default();
        let run = Arc::clone(engine).result_addr(rs.clone(), &addr, OutputMatcher::All, &opts);
        let built = tokio::time::timeout(std::time::Duration::from_secs(60), run).await??;
        htestkit::artifact_string(&built)
    };
    drain(rs).await;
    Ok(text)
}

/// A run sees its package, in `$PWD`, and its `hashin` does not hold it: two
/// targets that differ in nothing else have one `hashin` and other outputs. A
/// consumer switched from one to the other is built again. A new name in the
/// same package, which no run of `bash` sees, leaves it cached.
#[tokio::test(flavor = "multi_thread")]
async fn a_dep_of_another_package_is_another_dep() -> anyhow::Result<()> {
    for (file, [(package, out), (other, other_out)]) in [
        ("shared/x", [("a", "../shared/x"), ("b", "../shared/x")]),
        ("a/b/x", [("a", "b/x"), ("a/b", "x")]),
    ] {
        let root = hcore::fsutil::tempdir()?;
        let knobs = knobs(root.path());
        let write = |package: &str, build: String| -> anyhow::Result<()> {
            let dir = root.path().join(package);
            std::fs::create_dir_all(&dir)?;
            Ok(std::fs::write(dir.join("BUILD"), build)?)
        };
        let producer = |name: &str, out: &str| {
            format!(
                "target(name = \"{name}\", driver = \"bash\", out = \"{out}\",\n\
                 cache = {{\"key_on\": \"inputs\"}},\n\
                 run = \"echo ${{PWD##*/}} > $WORKSPACE_ROOT/{file}\")\n"
            )
        };
        write(package, producer("gen", out) + &producer("renamed", out))?;
        write(other, producer("gen", other_out))?;

        let mut seen = Vec::new();
        for (package, name) in [(package, "gen"), (package, "renamed"), (other, "gen")] {
            let dep = format!("//{package}:{name}");
            write(
                "c",
                format!(
                    "target(name = \"c\", driver = \"bash\", deps = {{\"in\": [\"{dep}\"]}},\n\
                     out = \"o\", run = \"read -r x < $SRC_IN; echo $x > $OUT\")\n"
                ),
            )?;
            let engine = engine(root.path(), &knobs, None)?;
            let (dep_key, _) = key(&engine, &dep).await?;
            let (own_key, _) = key(&engine, "//c:c").await?;
            seen.push((dep_key, own_key, text(&engine, "//c:c").await?));
        }
        let [first, renamed, moved] = seen.as_slice() else {
            anyhow::bail!("three deps");
        };
        assert_eq!(first, renamed, "the same package");
        assert_eq!(first.0, moved.0, "or this shows nothing: one hashin");
        let ends = |package: &str| format!("{}\n", package.rsplit('/').next().unwrap_or(package));
        assert_eq!(
            (&first.2, &moved.2),
            (&ends(package), &ends(other)),
            "what the consumer made of each"
        );
        assert_ne!(first.1, moved.1, "the consumer's key");
    }
    Ok(())
}

/// Drives `run` until `hp`, which it needs, has started, then `during` while
/// `hp` waits. `store` is where `hp` looks for `slow` and says it started.
async fn while_hp_runs<T>(
    store: &Path,
    run: impl Future<Output = T>,
    during: impl Future<Output = anyhow::Result<()>>,
) -> anyhow::Result<T> {
    let (slow, started) = (store.join("slow"), store.join("started"));
    if started.exists() {
        std::fs::remove_file(&started)?;
    }
    std::fs::write(&slow, b"")?;
    let during = async {
        while !started.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let res = during.await;
        // Also when it failed, or `hp` waits for ever.
        std::fs::remove_file(&slow)?;
        res
    };
    let both = async { tokio::join!(run, during) };
    let (out, during) = tokio::time::timeout(std::time::Duration::from_secs(60), both).await?;
    during?;
    Ok(out)
}

/// `heph tool clean <addr>`; how many entries it removed.
async fn clean(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<usize> {
    let stats = Arc::clone(engine)
        .clean(
            engine.new_state(),
            &heph::htmatcher::Matcher::Addr(parse_addr(addr)?),
            heph::engine::Discovery::Complete,
        )
        .await?;
    Ok(stats.revisions_removed)
}

/// A hit whose entry another process removes while its set is realized, with
/// no read of it held, is built again rather than failing the request.
#[tokio::test(flavor = "multi_thread")]
async fn a_hit_removed_while_realizing_is_rebuilt() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let cold = fleet.cold("x", &["//pkg:mid"]).await?;
    let run = cold.files("//pkg:mid", ResultOptions::default());
    let res = while_hp_runs(fleet.store.path(), run, async {
        assert_eq!(clean(&cold.engine, "//pkg:mid").await?, 1);
        Ok(())
    });
    assert_eq!(res.await??, Ok(()));
    assert_eq!(cold.runs(), 1);
    // Built, and so cached, again.
    assert_eq!(clean(&cold.engine, "//pkg:mid").await?, 1);
    Ok(())
}

/// The same with several callers in one request, each for its own group: two
/// that realize, and one that comes while the target is built again. When the
/// target writes the same bytes again, all callers get them. When it does not,
/// all callers fail. None gets the new bytes under the hashout that its
/// consumers are keyed on, nor files that the build then writes over.
#[tokio::test(flavor = "multi_thread")]
async fn callers_of_a_hit_removed_while_realizing_agree() -> anyhow::Result<()> {
    for rebuilt in ["old", "new"] {
        let fleet = Fleet::new()?;
        let (bytes, building) = (
            fleet.store.path().join("abc"),
            fleet.store.path().join("abc_started"),
        );
        std::fs::write(&bytes, "old")?;
        let cold = fleet.cold("x", &["//pkg:abc"]).await?;
        std::fs::remove_file(&building)?;

        let rs = cold.engine.new_state();
        let (addr, opts) = (parse_addr("//pkg:abc")?, ResultOptions::default());
        let group = |group: &str| {
            let outputs = OutputMatcher::Exact(vec![group.to_owned()]);
            Arc::clone(&cold.engine).result_addr(rs.clone(), &addr, outputs, &opts)
        };
        let late = async {
            while !building.exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            group("c").await
        };
        let all = async { tokio::join!(group("a"), group("b"), late) };
        let (a, b, c) = while_hp_runs(fleet.store.path(), all, async {
            std::fs::write(&bytes, rebuilt)?;
            assert_eq!(clean(&cold.engine, "//pkg:abc").await?, 1);
            Ok(())
        })
        .await?;
        for (group, res) in [("a", a), ("b", b), ("c", c)] {
            let got = res.ok().map(|r| crate::common::artifact_string(&r));
            let want = (rebuilt == "old").then(|| "old".to_owned());
            assert_eq!(got, want, "group {group}, rebuilt as {rebuilt}");
        }
        let failed: Vec<_> = rs.take_failures().iter().map(|f| f.addr.format()).collect();
        assert_eq!(failed.is_empty(), rebuilt == "old");
        assert!(failed.iter().all(|f| f == "//pkg:abc"), "{failed:?}");
        drain(rs).await;
    }
    Ok(())
}

/// A stale entry can be gone by the time its closure is realized. It is still
/// the reason that the target runs. The remote holds an entry for the same key,
/// and that entry is still not used. The key is set up as in `host_paths`.
#[tokio::test(flavor = "multi_thread")]
async fn a_stale_entry_removed_while_realizing_is_still_the_reason() -> anyhow::Result<()> {
    use crate::host_paths::{run, stale_reason};
    use heph::engine::event::BuildEventKind as K;
    let (store, remote) = (hcore::fsutil::tempdir()?, hcore::fsutil::tempdir()?);
    let root = hcore::fsutil::tempdir()?;
    let build = r#"
target(name = "hp", driver = "hostpaths", out = "o.txt", cache = {"remote": False, "key_on": "inputs"},
       run = "touch @STORE@/started; while [ -e @STORE@/slow ]; do sleep 0.05; done; echo hp > $OUT")
target(name = "st", driver = "hostpaths", hash_deps = ["//pkg:hp"], out = "s.txt",
       run = "echo st > $OUT")
"#;
    write_pkg(
        root.path(),
        &build.replace("@STORE@", &store.path().display().to_string()),
    );
    let path = store.path().join("path");

    // The remote's entry, which declares nothing.
    let uploads = Knobs::new(vec![]);
    uploads.set_remote(Some(true));
    let e = engine(root.path(), &uploads, Some(remote.path()))?;
    run(&e, "//pkg:st").await.ok();
    assert_eq!(clean(&e, "//pkg:st").await?, 1);
    // The local one, stale once its path is gone.
    let declares = Knobs::one_each([("st".to_owned(), path.clone())].into());
    declares.set_remote(Some(false));
    let e = engine(root.path(), &declares, Some(remote.path()))?;
    run(&e, "//pkg:st").await.ok();
    assert_eq!(declares.runs("st"), 1);
    std::fs::remove_file(&path)?;

    let e = engine(root.path(), &uploads, Some(remote.path()))?;
    assert_eq!(clean(&e, "//pkg:hp").await?, 1);
    let ran = while_hp_runs(store.path(), run(&e, "//pkg:st"), async {
        assert_eq!(clean(&e, "//pkg:st").await?, 1);
        Ok(())
    })
    .await?;
    ran.ok();
    let miss = hcore::events::CacheOutcomeKind::Miss;
    assert_eq!(ran.outcomes("//pkg:st"), [(miss, stale_reason(&path))]);
    let asked = ran.count(|e| matches!(e, K::RemoteCacheReadStart { .. }));
    assert_eq!(asked, 0, "the remote was asked");
    assert_eq!(uploads.runs("st"), 2);
    Ok(())
}

/// Cancelled while realizing, the request stops with nothing recorded as a
/// failure, and the consumer's lock is free: the next request builds it.
#[tokio::test(flavor = "multi_thread")]
async fn cancelled_while_realizing_leaves_no_lock() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let m = fleet.machine("x")?;
    let (slow, started) = (
        fleet.store.path().join("slow"),
        fleet.store.path().join("started"),
    );
    std::fs::write(&slow, b"")?;
    let rs = m.engine.new_state();
    // Its run stages nothing of `hp`'s, so only realizing starts `hp`.
    let (addr, opts) = (parse_addr("//pkg:through_hash")?, ResultOptions::default());
    let run = Arc::clone(&m.engine).result_addr(rs.clone(), &addr, OutputMatcher::All, &opts);
    let cancel = async {
        while !started.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        rs.ctoken().cancel();
    };
    let both = async { tokio::join!(run, cancel).0 };
    let res = tokio::time::timeout(std::time::Duration::from_secs(60), both).await?;
    assert!(res.is_err(), "the cancelled run finished");
    assert!(
        rs.take_failures().is_empty(),
        "a cancellation is no failure"
    );
    drain(rs).await;
    std::fs::remove_file(&slow)?;
    assert_eq!(
        m.files("//pkg:through_hash", ResultOptions::default())
            .await?,
        Ok(())
    );
    Ok(())
}

/// The same for a hit that realizes: it returns no file, and its entry does not
/// stay locked.
#[tokio::test(flavor = "multi_thread")]
async fn a_hit_cancelled_while_realizing_leaves_no_lock() -> anyhow::Result<()> {
    let fleet = Fleet::new()?;
    let cold = fleet.cold("x", &["//pkg:mid"]).await?;
    let rs = cold.engine.new_state();
    let (addr, opts) = (parse_addr("//pkg:mid")?, ResultOptions::default());
    let engine = Arc::clone(&cold.engine);
    let run = engine.result_addr(rs.clone(), &addr, OutputMatcher::All, &opts);
    let cancel = async {
        rs.ctoken().cancel();
        Ok(())
    };
    let res = while_hp_runs(fleet.store.path(), run, cancel).await?;
    assert!(res.is_err(), "the cancelled hit handed out its files");
    let failures = rs.take_failures();
    assert!(failures.is_empty(), "a cancellation is no failure");
    drain(rs).await;
    // Takes the target's gateway and waits for the entry's readers.
    assert_eq!(clean(&cold.engine, "//pkg:mid").await?, 1);
    let again = cold.files("//pkg:mid", ResultOptions::default()).await?;
    assert_eq!(again, Ok(()));
    Ok(())
}

/// One settled outcome per target: the pass that realizes is not counted.
#[tokio::test(flavor = "multi_thread")]
async fn a_realizing_miss_is_counted_once() -> anyhow::Result<()> {
    use heph::engine::event::BuildEventKind as K;
    let fleet = Fleet::new()?;
    let m = fleet.machine("x")?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = m.engine.new_state_with_events(true, Some(tx));
    let (addr, opts) = (parse_addr("//pkg:mid")?, ResultOptions::default());
    Arc::clone(&m.engine)
        .result_addr(rs.clone(), &addr, OutputMatcher::None, &opts)
        .await?;
    drain(rs).await;
    let mut seen = Vec::new();
    while let Ok(event) = rx.try_recv() {
        let (kind, of) = match event.kind {
            K::LocalCacheMiss { addr } => ("local miss", addr),
            K::RemoteCacheReadStart { addr } => ("asked", addr),
            K::RemoteCacheMiss { addr } => ("remote miss", addr),
            K::CacheOutcome { addr, .. } => ("outcome", addr),
            _ => continue,
        };
        if of == "//pkg:mid" {
            seen.push(kind);
        }
    }
    assert_eq!(seen, ["asked", "local miss", "remote miss", "outcome"]);
    Ok(())
}

// ---- What a run is told ----

/// The inputs of each run, in their order.
type Runs = Arc<Mutex<Vec<Vec<RunInput>>>>;

/// The bash driver under the name `told`, which keeps what each run was given.
struct Told {
    bash: pluginexec::Driver,
    runs: Runs,
}

#[async_trait::async_trait]
impl ManagedDriver for Told {
    fn config(&self, _: driver::ConfigRequest) -> anyhow::Result<driver::ConfigResponse> {
        let name = "told".to_owned();
        Ok(driver::ConfigResponse { name })
    }
    fn schema(&self) -> driver::DriverSchema {
        ManagedDriver::schema(&self.bash)
    }
    async fn parse(
        &self,
        req: driver::ParseRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<driver::ParseResponse> {
        ManagedDriver::parse(&self.bash, req, ctoken).await
    }
    async fn apply_transitive(
        &self,
        req: driver::ApplyTransitiveRequest,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<driver::ApplyTransitiveResponse> {
        ManagedDriver::apply_transitive(&self.bash, req, ctoken).await
    }
    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let inputs = req.inputs.iter().map(|i| i.input.clone()).collect();
        self.runs.lock().expect("runs").push(inputs);
        ManagedDriver::run(&self.bash, req, ctoken).await
    }
}

/// A workspace whose `//pkg` is `build`, with the drivers `told`, `bash`, `exec`
/// and those of `oci`. No host tool is on a target's `PATH`: a `run` has the
/// shell's builtins.
fn told(build: &str) -> anyhow::Result<(htestkit::Workspace, Runs)> {
    let runs = Runs::default();
    let bash = pluginexec::Driver::new_bash();
    let driver = Told {
        bash,
        runs: Arc::clone(&runs),
    };
    let ws = htestkit::WorkspaceBuilder::new()?
        .with_provider(|init| {
            Box::new(pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(pluginexec::Driver::new_bash()))
        .with_managed_driver(Box::new(pluginexec::Driver::new_exec()))
        .with_managed_driver(Box::new(driver))
        .with_plugin("oci", |_| {
            Ok(PluginParts::default()
                .with_managed_driver(Box::new(pluginoci::layer::Driver::new()))
                .with_managed_driver(Box::new(pluginoci::image::Driver::new()))
                .with_managed_driver(Box::new(pluginoci::push::Driver::new())))
        })
        .build()?;
    ws.write_build_file("pkg", build);
    Ok((ws, runs))
}

/// Deps of each kind. `twins` has the same bytes at the same path in two groups.
const DEPS: &str = r#"
target(name = "plain", driver = "bash", out = "plain.txt", run = "echo plain > $OUT")
target(name = "out", driver = "bash", cache = {"key_on": "output"}, support_files = ["out.sup"],
       out = "out.txt", run = "echo out > $OUT; echo sup > out.sup")
target(name = "ins", driver = "bash", cache = {"key_on": "inputs"}, support_files = ["ins.sup"],
       out = "ins.txt", run = "echo ins > $OUT; echo sup > ins.sup")
target(name = "twins", driver = "bash", cache = {"key_on": "inputs"},
       out = {"a": "same.txt", "b": "same.txt", "c": "c.txt"},
       run = "echo same > $OUT_A; echo c > $OUT_C")
target(name = "twins_out", driver = "bash",
       out = {"a": "same.txt", "b": "same.txt", "c": "c.txt"},
       run = "echo same > $OUT_A; echo c > $OUT_C")
target(name = "g", driver = "group", deps = [":ins", ":out"])
target(name = "gg", driver = "group", deps = [":g", ":plain"])
target(name = "moved_ins", driver = "relocate", dep = ":ins", prefix = "moved")
target(name = "moved_out", driver = "relocate", dep = ":out", prefix = "moved")
target(name = "moved_g", driver = "relocate", dep = ":g", prefix = "moved")
target(name = "g_moved", driver = "group", deps = [":moved_ins", ":out"])
"#;

/// `input` in one line: where it is from, its files, and what its driver is
/// told of its hash.
fn line(input: &RunInput) -> anyhow::Result<String> {
    let mut files = Vec::new();
    for entry in input.artifact.content.walk()? {
        files.push(entry?.path.display().to_string());
    }
    files.sort();
    let hashout = input.hashout()?;
    let of_content = input.artifact.content.hashout()?;
    assert!(!of_content.is_empty() && !of_content.contains(':'));
    let told = match hashout {
        None => "nothing",
        Some(hash) if hash == of_content => "hash",
        Some(_) => "another hash",
    };
    let support = match input.artifact.r#type {
        inputartifact::Type::Support => "support ",
        _ => "",
    };
    let from = &input.source_addr.name;
    Ok(format!("{from} {support}{}: {told}", files.join("+")))
}

/// A run is told the hash of an input's content exactly when the key of its
/// target holds it. What stands between the two, a group, doesn't matter; a
/// `relocate` is a target of its own, keyed on its output.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_is_told_the_hashes_that_its_key_holds() -> anyhow::Result<()> {
    const INS: [&str; 2] = [
        "ins pkg/ins.txt: nothing",
        "ins support pkg/ins.sup: nothing",
    ];
    const OUT: [&str; 2] = ["out pkg/out.txt: hash", "out support pkg/out.sup: hash"];
    const OUT_UNHASHED: [&str; 2] = [
        "out pkg/out.txt: nothing",
        "out support pkg/out.sup: nothing",
    ];
    let both = [INS, OUT].concat();
    let rows: &[(&str, &[&str])] = &[
        (r#"deps = [":plain"]"#, &["plain pkg/plain.txt: hash"]),
        (r#"deps = [":out"]"#, &OUT),
        (r#"deps = [":ins"]"#, &INS),
        (r#"tools = [":ins"]"#, &INS),
        (r#"deps = [":out", ":ins"]"#, &both),
        (r#"deps = [":g"]"#, &both),
        (r#"tools = [":g"]"#, &both),
        (
            r#"deps = [":gg"]"#,
            &[&both[..], &["plain pkg/plain.txt: hash"]].concat(),
        ),
        (
            r#"deps = [":moved_ins"]"#,
            &[
                "moved_ins moved/pkg/ins.txt: hash",
                "moved_ins support pkg/ins.sup: hash",
            ],
        ),
        (
            r#"deps = [":moved_out"]"#,
            &[
                "moved_out moved/pkg/out.txt: hash",
                "moved_out support pkg/out.sup: hash",
            ],
        ),
        (
            r#"deps = [":moved_g"]"#,
            &[
                "moved_g moved/pkg/ins.txt: hash",
                "moved_g moved/pkg/out.txt: hash",
                "moved_g support pkg/ins.sup: hash",
                "moved_g support pkg/out.sup: hash",
            ],
        ),
        (
            r#"deps = [":g_moved"]"#,
            &[
                "moved_ins moved/pkg/ins.txt: hash",
                "moved_ins support pkg/ins.sup: hash",
                OUT[0],
                OUT[1],
            ],
        ),
        (
            r#"deps = [":twins"]"#,
            &[
                "twins pkg/c.txt: nothing",
                "twins pkg/same.txt: nothing",
                "twins pkg/same.txt: nothing",
            ],
        ),
        (r#"deps = [":twins|b"]"#, &["twins pkg/same.txt: nothing"]),
        (
            r#"deps = [":twins_out"]"#,
            &[
                "twins_out pkg/c.txt: hash",
                "twins_out pkg/same.txt: hash",
                "twins_out pkg/same.txt: hash",
            ],
        ),
        // One dep twice: each time as its own input says.
        (
            r#"deps = [":ins"], tools = [":ins"]"#,
            &[INS[0], INS[0], INS[1], INS[1]],
        ),
        (
            r#"deps = [":out"], tools = [":out"]"#,
            &[OUT[0], OUT[0], OUT[1], OUT[1]],
        ),
        // No key covers a dep that isn't hashed, whatever its target says.
        (r#"runtime_deps = [":out"]"#, &OUT_UNHASHED),
        (r#"runtime_deps = [":ins"]"#, &INS),
        (r#"runtime_deps = [":g"]"#, &[INS, OUT_UNHASHED].concat()),
        // Hashed and not: each time as its own input says.
        (
            r#"deps = [":out"], runtime_deps = [":out"]"#,
            &[OUT[0], OUT_UNHASHED[0], OUT[1], OUT_UNHASHED[1]],
        ),
        (
            r#"deps = [":ins"], runtime_deps = [":ins"]"#,
            &[INS[0], INS[0], INS[1], INS[1]],
        ),
        // Two inputs of one id, of which the target's own source is hashed.
        (
            r#"runtime_deps = ["//@heph/introspect:outputs", ":out"], codegen = "in_place""#,
            &["file pkg/@SELF@: hash", OUT_UNHASHED[0], OUT_UNHASHED[1]],
        ),
    ];
    let mut build = DEPS.to_owned();
    for (i, (deps, _)) in rows.iter().enumerate() {
        build += &format!(
            "target(name = \"use{i}\", driver = \"told\", {deps}, out = \"u{i}\", \
             run = \"echo {i} > $OUT\")\n"
        );
    }
    let (ws, runs) = told(&build)?;
    for (i, (deps, want)) in rows.iter().enumerate() {
        let file = format!("u{i}");
        if deps.contains("introspect") {
            ws.write_file(&format!("pkg/{file}"), "the source");
        }
        let built = ws.run(&format!("//pkg:use{i}")).await;
        built.with_context(|| (*deps).to_owned())?;
        let run = runs.lock().expect("runs").pop().context("it ran")?;
        let mut lines = run.iter().map(line).collect::<anyhow::Result<Vec<_>>>()?;
        lines.sort();
        let want = want.iter().map(|line| line.replace("@SELF@", &file));
        assert_eq!(lines, want.collect::<Vec<_>>(), "{deps}");
    }
    Ok(())
}

/// Two deps whose files share a directory, and what they were built with.
const SHARED_DIR: &str = r#"
target(name = "a", driver = "bash", cache = {"key_on": "@ON@"}, out = "d/a.txt",
       run = "read x < @STORE@/a; echo $x > $OUT")
target(name = "b", driver = "bash", cache = {"key_on": "@ON@"}, out = "d/b.txt",
       run = "read x < @STORE@/b; echo $x > $OUT")
target(name = "bash", driver = "bash", deps = {"in": [":a", ":b"]}, read_only_deps = ["in"],
       out = "o.txt", run = "for f in $SRC_IN; do echo ${f#$WORKSPACE_ROOT/}; done > $OUT")
target(name = "exec", driver = "exec", deps = {"in": [":a", ":b"]}, read_only_deps = ["in"],
       out = "o.txt",
       run = ["/bin/sh", "-c", "for f in $SRC_IN; do echo ${f#$WORKSPACE_ROOT/}; done > $OUT"])
"#;

/// With `"inputs"`, two machines whose `a` and `b` have different bytes give
/// `bash` and `exec` one key, so a run must make the same output on both. When
/// the deps are linked read-only, the first is listed as the directory and the
/// second as its file, so a run sees in `$SRC` which came first. With
/// `"output"` that order depends on their content, and the key holds it.
#[tokio::test(flavor = "multi_thread")]
async fn one_key_gives_one_src_whatever_the_content() -> anyhow::Result<()> {
    // The store of both machines: it is in the command, so in the key.
    let store = tempfile::tempdir()?;
    for on in ["inputs", "output"] {
        let mut machines = Vec::new();
        // By the hash of its content, `a` is first and then second.
        for (a, b, a_is_first) in [("1", "2", true), ("4", "3", false)] {
            std::fs::write(store.path().join("a"), format!("{a}\n"))?;
            std::fs::write(store.path().join("b"), format!("{b}\n"))?;
            let build = SHARED_DIR.replace("@STORE@", &store.path().display().to_string());
            let (ws, _) = told(&build.replace("@ON@", on))?;
            let mut hashes = Vec::new();
            for dep in ["//pkg:a", "//pkg:b"] {
                let built = ws.run(dep).await?;
                let [artifact] = built.artifacts.as_slice() else {
                    anyhow::bail!("{dep} has one output");
                };
                hashes.push(artifact.hashout()?);
            }
            assert_eq!(hashes.is_sorted(), a_is_first, "{hashes:?}");
            let mut made = Vec::new();
            for driver in ["bash", "exec"] {
                let addr = format!("//pkg:{driver}");
                let src = htestkit::artifact_string(&*ws.run(&addr).await?);
                assert!(
                    ["pkg/d\npkg/d/a.txt\n", "pkg/d\npkg/d/b.txt\n"].contains(&src.as_str()),
                    "{src}"
                );
                made.push((key(&ws.engine, &addr).await?.0, src));
            }
            machines.push(made);
        }
        let [first, second] = machines.as_slice() else {
            anyhow::bail!("two machines");
        };
        for (first, second) in first.iter().zip(second) {
            if on == "inputs" {
                assert_eq!(first, second);
            } else {
                assert_ne!(first.0, second.0, "the key");
                assert_ne!(first.1, second.1, "what is made");
            }
        }
    }
    Ok(())
}

/// A registry that has every blob, and says which requests it got.
fn registry() -> anyhow::Result<(String, Arc<Mutex<Vec<String>>>)> {
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let at = listener.local_addr()?.to_string();
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&asked);
    std::thread::spawn(move || {
        while let Ok((socket, _)) = listener.accept() {
            let answer = || -> std::io::Result<()> {
                let mut from = BufReader::new(&socket);
                let mut request = String::new();
                from.read_line(&mut request)?;
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    from.read_line(&mut header)?;
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap_or(0);
                    }
                }
                std::io::copy(&mut from.take(length), &mut std::io::sink())?;
                let mut words = request.split_whitespace();
                let (method, path) = (words.next(), words.next().unwrap_or_default());
                let head = match method {
                    Some("PUT") => format!("201 Created\r\nLocation: {path}"),
                    _ => "200 OK".to_owned(),
                };
                let method = method.unwrap_or_default();
                log.lock().expect("log").push(format!("{method} {path}"));
                write!(
                    &socket,
                    "HTTP/1.1 {head}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
            };
            // An error with one client must not stop the registry for the next.
            drop(answer());
        }
    });
    Ok((at, asked))
}

/// `oci.push` with `${image_hashout}` makes the tag from the image's content.
/// The key of a push of a `"key_on": "inputs"` image does not hold that content,
/// so the push fails before it sends the registry a request. Otherwise it
/// pushes, and the tag is the hash.
#[tokio::test(flavor = "multi_thread")]
async fn a_push_makes_no_tag_of_what_its_key_does_not_hold() -> anyhow::Result<()> {
    let (at, asked) = registry()?;
    let mut build = r#"
target(name = "conf", driver = "bash", run = "echo k=v > $OUT", out = "app.conf")
target(name = "etc", driver = "oci.layer", srcs = [":conf"], prefix = "/etc")
target(name = "ins", driver = "oci.image", layers = [":etc"], platforms = ["linux/amd64"],
       cache = {"key_on": "inputs"})
target(name = "out", driver = "oci.image", layers = [":etc"], platforms = ["linux/amd64"],
       cache = {"key_on": "output"})
target(name = "default", driver = "oci.image", layers = [":etc"], platforms = ["linux/amd64"])
target(name = "g_ins", driver = "group", deps = [":ins"])
target(name = "g_out", driver = "group", deps = [":out"])
target(name = "moved_ins", driver = "relocate", dep = ":ins[**/*.tar]", prefix = "moved")
"#
    .to_owned();
    // The image, the tag, and the target that has the hash of the tag, or in
    // whose place it is refused.
    let rows = [
        ("ins", "v-${image_hashout}", Err("ins")),
        ("g_ins", "v-${image_hashout}", Err("ins")),
        ("ins", "fixed", Ok(None)),
        ("g_ins", "fixed", Ok(None)),
        ("out", "v-${image_hashout}", Ok(Some("out"))),
        ("g_out", "v-${image_hashout}", Ok(Some("out"))),
        ("default", "v-${image_hashout}", Ok(Some("default"))),
        ("moved_ins", "v-${image_hashout}", Ok(Some("moved_ins"))),
    ];
    for (i, (image, tag, _)) in rows.iter().enumerate() {
        build += &format!(
            "target(name = \"push{i}\", driver = \"oci.push\", image = \":{image}\", \
             ref = \"{at}/app:{tag}\", insecure = True)\n"
        );
    }
    let (ws, _) = told(&build)?;
    for (i, (image, tag, want)) in rows.into_iter().enumerate() {
        asked.lock().expect("asked").clear();
        let pushed = ws.run(&format!("//pkg:push{i}")).await;
        let asked = asked.lock().expect("asked").clone();
        let tag = match want {
            Err(of) => {
                let why = pushed.err().context("the key holds no hash")?;
                assert_eq!(
                    format!("{why:#}"),
                    format!(
                        "//pkg:push{i}: substitute oci_push `ref`: `ref` of \
                         //pkg:push{i} uses `${{image_hashout}}`, the hash of the content of the \
                         image //pkg:{of}. heph can't give it: //pkg:{of} has `\"key_on\": \
                         \"inputs\"` in its `cache` (written there, or its driver's default), so \
                         heph goes by what the image is built from and would not notice other \
                         content. Set `\"key_on\": \"output\"` in the `cache` of //pkg:{of}, or \
                         write `ref` without `${{image_hashout}}`."
                    )
                );
                assert_eq!(asked, Vec::<String>::new(), "{image}");
                continue;
            }
            Ok(None) => tag.to_owned(),
            Ok(Some(of)) => {
                let image = ws.run_addr_outputs(&format!("//pkg:{of}"), &[""]).await?;
                let [archive] = image.artifacts.as_slice() else {
                    anyhow::bail!("{of} has one archive");
                };
                format!("v-{}", archive.hashout()?)
            }
        };
        let reference = htestkit::artifact_string(&*pushed?);
        assert_eq!(reference.trim(), format!("{at}/app:{tag}"), "{image}");
        let manifest = format!("PUT /v2/app/manifests/{tag}");
        assert_eq!(asked.last(), Some(&manifest), "{image}");
    }
    Ok(())
}

/// The def hash and the key of targets with and without such a dep: a change
/// of what a run is told of its inputs rebuilds nothing.
#[tokio::test(flavor = "multi_thread")]
async fn keys_with_and_without_such_a_dep_are_as_they_were() -> anyhow::Result<()> {
    let (ws, _) = told(
        r#"
target(name = "out", driver = "bash", out = "d/out.txt", support_files = ["out.sup"],
       run = "echo out > $OUT; echo sup > out.sup")
target(name = "ins", driver = "bash", out = "d/ins.txt", support_files = ["ins.sup"],
       cache = {"key_on": "inputs"}, run = "echo ins > $OUT; echo sup > ins.sup")
target(name = "of_out", driver = "bash", deps = {"in": [":out"]}, read_only_deps = ["in"],
       out = "o.txt", run = "echo $SRC_IN > $OUT")
target(name = "of_ins", driver = "bash", deps = {"in": [":ins"]}, read_only_deps = ["in"],
       out = "o.txt", run = "echo $SRC_IN > $OUT")
target(name = "of_both", driver = "bash", deps = {"in": [":ins", ":out"]}, tools = [":ins"],
       runtime_deps = [":out"], out = "o.txt", run = "echo $SRC_IN > $OUT")
target(name = "img", driver = "oci.image", layers = [":etc"], platforms = ["linux/amd64"])
target(name = "etc", driver = "oci.layer", srcs = [":out"], prefix = "/etc")
target(name = "push", driver = "oci.push", image = ":img", ref = "reg.invalid/a:${image_hashout}")
"#,
    )?;
    // What a key holds of a dep keyed on its inputs is by platform.
    let by_platform = |linux_amd64, linux_arm64, darwin_arm64| match (
        std::env::consts::OS,
        std::env::consts::ARCH,
    ) {
        ("linux", "x86_64") => linux_amd64,
        ("linux", _) => linux_arm64,
        _ => darwin_arm64,
    };
    // The two for Linux were computed outside of heph, from the table in
    // `docs/CACHE_KEYS.md`; the same way gives the ones for macOS.
    let of_ins = by_platform(
        "k4-e5c7515b508fca41",
        "k4-a518483fb92806dc",
        "k4-2db7c2184803e13f",
    );
    let of_both = by_platform(
        "k4-0acda3c828c732dd",
        "k4-f60678dce424b5a3",
        "k4-f5eb73ead455df7f",
    );
    let recorded = [
        ("out", "6b571a8b2655efa5", "k4-d28de24fd7e6c72b"),
        ("ins", "d695b1d4bd8c08d1", "k4-642f3c05a13172eb"),
        ("of_out", "de34c6dc26ccaeab", "k4-b05c7232e32499af"),
        ("of_ins", "de34c6dc26ccaeab", of_ins),
        ("of_both", "f6ded35083ef520b", of_both),
        ("push", "ff1aa7da4ae41f34", "k4-b33f5024a9ab66ed"),
    ];
    let mut now = Vec::new();
    for (name, _, _) in recorded {
        let addr = parse_addr(&format!("//pkg:{name}"))?;
        let rs = ws.engine.new_state();
        let def = Arc::clone(&ws.engine).get_def(rs, &addr).await?;
        let def = String::from_utf8(def.target_def.hash.clone())?;
        let (key, _) = key(&ws.engine, &addr.format()).await?;
        now.push((name, def, key));
    }
    let now: Vec<_> = now
        .iter()
        .map(|(name, def, key)| (*name, def.as_str(), key.as_str()))
        .collect();
    assert_eq!(now, recorded);
    Ok(())
}
