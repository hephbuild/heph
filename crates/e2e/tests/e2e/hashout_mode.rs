//! `cache.remote = "hashout"` over the real engine and BUILD files (spec
//! "published output hashes"): a target whose files stay off the remote cache
//! and whose output hashes go there instead. The object itself is tested in
//! the engine's `published_hashes`.
//!
//! `//pkg:hp` runs under the counting `hostpaths` driver of [`host_paths`],
//! standing in for nix.
//!
//! [`host_paths`]: super::host_paths

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::drain;
use crate::hashin_mode::{self, Fleet};
use crate::host_paths::{self, Knobs, engine, write_pkg};
use crate::run_json::run_json;
use anyhow::Context as _;
use hcore::events::BuildEventKind as K;
use heph::engine::{Engine, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use heph::htmatcher::Matcher;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// `hp` writes a new value each run; `mid` reads it, and `fixed`'s is constant.
const BUILD: &str = r#"
target(name = "hp", driver = "hostpaths", run = "echo $RANDOM$RANDOM$RANDOM > $OUT",
       out = "o.txt", cache = {"remote": @REMOTE@})
target(name = "mid", driver = "hostpaths", deps = {"in": ["//pkg:hp"]},
       run = "cat $SRC_IN > /dev/null; echo mid > $OUT", out = "m.txt", cache = {"remote": False})
target(name = "fixed", driver = "hostpaths", run = "echo fixed > $OUT",
       out = "f.txt", cache = {"remote": @REMOTE@})
target(name = "over_fixed", driver = "hostpaths", deps = {"in": ["//pkg:fixed"]},
       run = "cat $SRC_IN > $OUT", out = "of.txt", cache = {"remote": False})
"#;

/// A machine of its own, sharing `remote`.
struct Machine {
    engine: Arc<Engine>,
    knobs: Arc<Knobs>,
    _root: hcore::fsutil::TempDir,
}

impl Machine {
    fn new(mode: &str, remote: &Path) -> anyhow::Result<Self> {
        Self::with(&BUILD.replace("@REMOTE@", mode), remote)
    }

    fn with(build: &str, remote: &Path) -> anyhow::Result<Self> {
        let root = hcore::fsutil::tempdir()?;
        write_pkg(root.path(), build);
        let knobs = Knobs::new(vec![root.path().join("store-path")]);
        Ok(Self {
            engine: engine(root.path(), &knobs, Some(remote))?,
            knobs,
            _root: root,
        })
    }

    async fn run(&self, addr: &str, force: bool) -> anyhow::Result<()> {
        let rs = self.engine.new_state();
        let opts = ResultOptions {
            force,
            ..Default::default()
        };
        Arc::clone(&self.engine)
            .result_addr(rs.clone(), &parse_addr(addr)?, OutputMatcher::All, &opts)
            .await?;
        drain(rs).await;
        Ok(())
    }

    async fn hashin(&self, addr: &str) -> anyhow::Result<String> {
        let rs = self.engine.new_state();
        let meta = Arc::clone(&self.engine)
            .meta(rs.clone(), &parse_addr(addr)?)
            .await?;
        drain(rs).await;
        Ok(meta.hashin)
    }
}

/// Every object on the remote, by name relative to it.
pub(crate) fn objects(remote: &Path) -> anyhow::Result<BTreeMap<String, Vec<u8>>> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![remote.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("list {}", dir.display()))? {
            let path = entry?.path();
            if path.is_dir() {
                dirs.push(path);
                continue;
            }
            let name = path.strip_prefix(remote)?.display().to_string();
            found.insert(name, std::fs::read(&path)?);
        }
    }
    Ok(found)
}

/// Only the hashes reach the remote, from a run that has declared a host path
/// too, and a local hit sends nothing (E6). `False` sends nothing at all.
#[tokio::test(flavor = "multi_thread")]
async fn only_a_run_publishes_and_only_hashes() -> anyhow::Result<()> {
    let remote = hcore::fsutil::tempdir()?;
    let off = Machine::new("False", remote.path())?;
    off.run("//pkg:hp", false).await?;
    assert_eq!(objects(remote.path())?, BTreeMap::new());

    let machine = Machine::new("\"hashout\"", remote.path())?;
    machine.run("//pkg:hp", false).await?;
    let name = format!("pkg/hp/{}/hashes-v1", machine.hashin("//pkg:hp").await?);
    let sent = objects(remote.path())?;
    assert_eq!(sent.keys().collect::<Vec<_>>(), [&name]);

    std::fs::remove_file(remote.path().join(&name))?;
    machine.run("//pkg:hp", false).await?;
    assert_eq!(machine.knobs.runs("hp"), 1, "want a local hit");
    assert_eq!(objects(remote.path())?, BTreeMap::new(), "a hit published");
    Ok(())
}

/// D5: a second machine whose output differs leaves the object as it is, until
/// its run is forced.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_run_replaces_the_published_hashes() -> anyhow::Result<()> {
    let remote = hcore::fsutil::tempdir()?;
    let one = Machine::new("\"hashout\"", remote.path())?;
    one.run("//pkg:hp", false).await?;
    let first = objects(remote.path())?;
    assert_eq!(first.len(), 1);

    let two = Machine::new("\"hashout\"", remote.path())?;
    two.run("//pkg:hp", false).await?;
    assert_eq!(two.knobs.runs("hp"), 1);
    assert_eq!(objects(remote.path())?, first, "a plain run replaced it");

    two.run("//pkg:hp", true).await?;
    let forced = objects(remote.path())?;
    assert!(forced.keys().eq(first.keys()), "{forced:?}");
    assert_ne!(forced, first, "a forced run did not replace it");
    Ok(())
}

/// A store that cannot be written costs the build nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_upload_does_not_fail_the_run() -> anyhow::Result<()> {
    let dir = hcore::fsutil::tempdir()?;
    // The bucket's `pkg` is a file, so no object can go under it.
    std::fs::write(dir.path().join("pkg"), b"")?;
    let machine = Machine::new("\"hashout\"", dir.path())?;
    machine.run("//pkg:mid", false).await?;
    assert_eq!(objects(dir.path())?.len(), 1, "the file alone");
    Ok(())
}

/// `heph run`'s request for the files of `addr`; what failed, if it did.
async fn attempt(engine: &Arc<Engine>, addr: &str) -> anyhow::Result<Result<(), String>> {
    let rs = engine.new_state();
    let addr = parse_addr(addr)?;
    let opts = ResultOptions::default();
    let run = Arc::clone(engine).result_addr(rs.clone(), &addr, OutputMatcher::All, &opts);
    let res = tokio::time::timeout(std::time::Duration::from_secs(60), run).await?;
    let failures = rs.take_failures();
    drain(rs).await;
    Ok(res.map(drop).map_err(|_marker| {
        let texts = failures.iter().map(|f| crate::common::failure_text(f));
        texts.collect::<Vec<_>>().join("\n")
    }))
}

/// The published object of `//pkg:<name>` on `remote`, the one it has.
fn object_of(remote: &Path, name: &str) -> anyhow::Result<PathBuf> {
    let dir = format!("pkg/{name}/");
    let held: Vec<String> = objects(remote)?
        .into_keys()
        .filter(|key| key.starts_with(&dir))
        .collect();
    let [key] = held.as_slice() else {
        anyhow::bail!("want the hashes of {name} alone, got {held:?}")
    };
    assert!(key.ends_with("/hashes-v1"), "{key}");
    Ok(remote.join(key))
}

/// The point of the mode: on an empty machine whose remote has the dependents,
/// however they reach the target, they are hits, and it never runs. The remote
/// has nothing of it but its hashes. Their files run it, once, and as it makes
/// what was published they stand.
#[tokio::test(flavor = "multi_thread")]
async fn a_cold_hit_never_runs_the_dep() -> anyhow::Result<()> {
    let fleet = Fleet::of("hashout")?;
    let addrs = [
        "//pkg:through_group",
        "//pkg:through_hash",
        "//pkg:through_read",
        "//pkg:both",
        "//pkg:test",
    ];
    let warm = fleet.machine("x")?;
    let mut warm_keys = Vec::new();
    for addr in addrs {
        hashin_mode::resolve(&warm.engine, addr).await?;
        warm_keys.push(hashin_mode::key(&warm.engine, addr).await?);
    }
    assert_eq!(warm.runs(), 1);
    object_of(fleet.remote.path(), "hp")?;

    let cold = fleet.machine("x")?;
    for (addr, warm_key) in addrs.into_iter().zip(warm_keys) {
        hashin_mode::resolve(&cold.engine, addr).await?;
        assert_eq!(cold.runs(), 0, "{addr} ran it");
        let (hashin, realize) = hashin_mode::key(&cold.engine, addr).await?;
        assert_eq!(realize, ["//pkg:hp"], "{addr}");
        // From a run there, from the object here: one key.
        assert_eq!(warm_key, (hashin, vec![]), "{addr}");
    }
    for addr in addrs {
        assert_eq!(attempt(&cold.engine, addr).await?, Ok(()), "{addr}");
        assert_eq!(cold.runs(), 1, "{addr}");
    }
    Ok(())
}

/// I9: without a usable object the target is resolved, so it runs, and its
/// dependent is the same hit. The first row, a good object, runs nothing.
#[tokio::test(flavor = "multi_thread")]
async fn an_unusable_object_means_resolve() -> anyhow::Result<()> {
    type Edit = fn(Vec<u8>) -> Option<Vec<u8>>;
    let rows: [(&str, usize, Edit); 5] = [
        ("good", 0, Some),
        ("missing", 1, |_| None),
        ("empty", 1, |_| Some(vec![])),
        ("truncated", 1, |mut b| {
            b.pop();
            Some(b)
        }),
        ("unknown version", 1, |mut b| {
            if let Some(version) = b.first_mut() {
                *version = 9;
            }
            Some(b)
        }),
    ];
    for (case, runs, edit) in rows {
        let fleet = Fleet::of("hashout")?;
        let cold = fleet.cold("x", &["//pkg:mid"]).await?;
        let object = object_of(fleet.remote.path(), "hp")?;
        let good = std::fs::read(&object)?;
        let spoil = || match edit(good.clone()) {
            Some(bytes) => std::fs::write(&object, bytes),
            None => std::fs::remove_file(&object),
        };
        spoil()?;
        hashin_mode::resolve(&cold.engine, "//pkg:mid").await?;
        assert_eq!(cold.runs(), runs, "{case}");

        // Asked for its files, on another machine, for the events. A run of
        // `hp` there or here publishes a good object again.
        let cold = fleet.machine("x")?;
        spoil()?;
        let mid = host_paths::run(&cold.engine, "//pkg:mid").await;
        mid.ok();
        let hit = (hcore::events::CacheOutcomeKind::RemoteHit, None);
        assert_eq!(mid.outcomes("//pkg:mid"), [hit], "{case}");
        assert_eq!(cold.runs(), 1, "{case}");
    }
    Ok(())
}

/// What was read is kept: a second run needs no object on the remote.
#[tokio::test(flavor = "multi_thread")]
async fn the_local_object_is_enough() -> anyhow::Result<()> {
    let fleet = Fleet::of("hashout")?;
    let cold = fleet.cold("x", &["//pkg:mid"]).await?;
    hashin_mode::resolve(&cold.engine, "//pkg:mid").await?;
    std::fs::remove_dir_all(fleet.remote.path().join("pkg"))?;
    let again = engine(cold.root.path(), &cold.knobs, None)?;
    hashin_mode::resolve(&again, "//pkg:mid").await?;
    assert_eq!(cold.runs(), 0);
    Ok(())
}

/// A live local entry has the real hashes, so it wins over an object that
/// differs: nothing was only read. One whose host path is gone is not live,
/// but its hashes still key a dependent without a run.
#[tokio::test(flavor = "multi_thread")]
async fn a_live_local_entry_wins_over_an_object() -> anyhow::Result<()> {
    let fleet = Fleet::disagreeing()?;
    let m = fleet.cold("x", &["//pkg:hp"]).await?;
    hashin_mode::resolve(&m.engine, "//pkg:hp").await?;
    assert_eq!(m.runs(), 1);
    let (hashin, realize) = hashin_mode::key(&m.engine, "//pkg:mid").await?;
    assert_eq!(realize, Vec::<String>::new());
    assert_eq!(attempt(&m.engine, "//pkg:mid").await?, Ok(()));
    assert_eq!(m.runs(), 1);

    std::fs::remove_file(fleet.store.path().join("path"))?;
    let stale = hashin_mode::key(&m.engine, "//pkg:mid").await?;
    assert_eq!(stale, (hashin, vec!["//pkg:hp".to_owned()]));
    assert_eq!(m.runs(), 1, "keying a dependent ran it");
    Ok(())
}

/// `a` and `b` over it publish their hashes, `h` over `a` is an "inputs" one.
const CHAIN: &str = r#"
target(name = "a", driver = "hostpaths", run = "echo a > $OUT", out = "a.txt",
       cache = {"remote": "hashout"})
target(name = "b", driver = "hostpaths", deps = {"in": [":a"]}, run = "cat $SRC_IN > $OUT",
       out = "b.txt", cache = {"remote": "hashout"})
target(name = "h", driver = "hostpaths", deps = {"in": [":a"]}, run = "cat $SRC_IN > $OUT",
       out = "h.txt", cache = {"remote": False, "key_on": "inputs"})
target(name = "over_b", driver = "bash", deps = {"in": [":b"]}, run = "cat $SRC_IN > $OUT", out = "ob.txt")
target(name = "top", driver = "bash", deps = {"in": [":over_b"]}, run = "cat $SRC_IN > $OUT", out = "t.txt")
target(name = "over_h", driver = "bash", deps = {"in": [":h"]}, run = "cat $SRC_IN > $OUT", out = "oh.txt")
"#;

/// The read set is transitive: through a cached dep, through another target
/// whose hashes were read, and through an "inputs" one (H8). Each entry has the
/// hashes the key used, and none for an "inputs" target.
#[tokio::test(flavor = "multi_thread")]
async fn the_read_set_is_transitive() -> anyhow::Result<()> {
    let remote = hcore::fsutil::tempdir()?;
    let rows: [(&str, &[(&str, bool)]); 3] = [
        ("//pkg:over_b", &[("//pkg:a", true), ("//pkg:b", true)]),
        ("//pkg:top", &[("//pkg:a", true), ("//pkg:b", true)]),
        ("//pkg:over_h", &[("//pkg:a", true), ("//pkg:h", false)]),
    ];
    let warm = Machine::with(CHAIN, remote.path())?;
    for (addr, _) in rows {
        warm.run(addr, false).await?;
    }
    for (addr, want) in rows {
        let cold = Machine::with(CHAIN, remote.path())?;
        hashin_mode::resolve(&cold.engine, addr).await?;
        let rs = cold.engine.new_state();
        let meta = Arc::clone(&cold.engine)
            .meta(rs.clone(), &parse_addr(addr)?)
            .await?;
        drain(rs).await;
        let set: Vec<_> = meta.realize.iter().collect();
        let got: Vec<_> = set
            .iter()
            .map(|t| (t.addr.format(), t.read.is_some()))
            .collect();
        let want: Vec<_> = want.iter().map(|(a, r)| ((*a).to_owned(), *r)).collect();
        assert_eq!(got, want, "{addr}");
        for name in ["a", "b", "h"] {
            assert_eq!(cold.knobs.runs(name), 0, "{addr}: {name}");
        }
        assert_eq!(attempt(&cold.engine, addr).await?, Ok(()), "{addr}");
        for (addr, _) in &want {
            let name = addr.trim_start_matches("//pkg:");
            assert_eq!(cold.knobs.runs(name), 1, "{name}");
        }
    }
    Ok(())
}

/// I2: hashes that turn out to be another machine's key nothing that runs and
/// hand out no file, and fail nothing: the dependent is keyed again on the
/// real ones, once, and stored under that key alone. A hit nobody reads stands
/// (E2).
#[tokio::test(flavor = "multi_thread")]
async fn a_difference_rekeys_the_consumer() -> anyhow::Result<()> {
    for (case, warm, addr) in [
        ("a miss", "//pkg:hp", "//pkg:mid"),
        ("a hit's files", "//pkg:mid", "//pkg:mid"),
        ("a missing test over a hit", "//pkg:mid", "//pkg:test"),
        ("an uncached one", "//pkg:hp", "//pkg:uncached"),
    ] {
        let fleet = Fleet::disagreeing()?;
        let cold = fleet.cold("x", &[warm]).await?;
        if warm == "//pkg:mid" {
            hashin_mode::resolve(&cold.engine, warm).await?;
            assert_eq!(cold.runs(), 0, "{case}");
        }
        let (unconfirmed, read) = hashin_mode::key(&cold.engine, addr).await?;
        assert_eq!(read, ["//pkg:hp"], "{case}");
        let before = objects(fleet.remote.path())?;
        assert_eq!(attempt(&cold.engine, addr).await?, Ok(()), "{case}");
        assert_eq!(cold.runs(), 1, "{case}");

        let (confirmed, read) = hashin_mode::key(&cold.engine, addr).await?;
        assert_eq!(read, Vec::<String>::new(), "{case}");
        // `mid` is keyed again and makes the same bytes, so `test`, over it
        // alone, keeps its key.
        let same = addr == "//pkg:test";
        assert_eq!(confirmed == unconfirmed, same, "{case}");
        let after = objects(fleet.remote.path())?;
        let new: Vec<_> = after.keys().filter(|k| !before.contains_key(*k)).collect();
        assert!(
            same || !new.iter().any(|k| k.contains(&unconfirmed)),
            "{case}: {new:?}"
        );
        // The published hashes are the other machine's still (D5).
        let changed = before.iter().find(|(k, v)| after.get(*k) != Some(*v));
        assert_eq!(changed, None, "{case}");
    }
    Ok(())
}

/// I8: a forced selection that has the target runs it, and its dependents are
/// keyed on what that made, whatever was published: nothing is compared, so
/// nothing is said to differ.
#[tokio::test]
async fn a_forced_dep_is_not_read() -> anyhow::Result<()> {
    use heph::htmatcher::Matcher;
    let fleet = Fleet::disagreeing()?;
    let cold = fleet.cold("x", &["//pkg:mid"]).await?;
    let addrs = ["//pkg:hp", "//pkg:mid"].map(|a| parse_addr(a).map(Matcher::Addr));
    let both = Matcher::Or(addrs.into_iter().collect::<Result<_, _>>()?);
    let opts = ResultOptions {
        force: true,
        ..Default::default()
    };
    let rs = cold.engine.new_state();
    let run = Arc::clone(&cold.engine).result(rs.clone(), &both, OutputMatcher::All, &opts);
    let run = tokio::time::timeout(std::time::Duration::from_secs(60), run);
    let (res, log) = differences(run).await;
    let failures = rs.take_failures();
    drain(rs).await;
    let failed: Vec<_> = failures
        .iter()
        .map(|f| crate::common::failure_text(f))
        .collect();
    assert_eq!(failed, Vec::<String>::new());
    assert_eq!(res??.ok.len(), 2);
    assert_eq!(cold.runs(), 1);
    assert_eq!(log, Vec::<String>::new());
    Ok(())
}

/// `fut`, and each warning it gave of a target that differs from its published
/// hashes. Only what the calling thread logs is seen, so the test needs the
/// current-thread runtime.
async fn differences<F: std::future::Future>(fut: F) -> (F::Output, Vec<String>) {
    let warn = tracing_subscriber::filter::LevelFilter::WARN;
    let (out, log) = crate::codegen_index_write::capture_logs(warn, fut).await;
    let said = log
        .lines()
        .filter(|l| l.contains("differs from the output hashes published for it"))
        .map(str::to_owned)
        .collect();
    (out, said)
}

/// `--shell=//pkg:local` on a dependent enters it, though the dependent is a hit
/// on its published hashes.
#[tokio::test(flavor = "multi_thread")]
async fn a_shell_in_the_dep_is_entered() -> anyhow::Result<()> {
    use heph::engine::{InteractiveInner, InteractiveWrapper, ShellTarget};
    let fleet = Fleet::of("hashout")?;
    let cold = fleet.cold("x", &["//pkg:over_local"]).await?;
    let entered = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&entered);
    let terminal: InteractiveWrapper = Arc::new(move |inner: InteractiveInner| {
        count.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            let mut typed = "echo l > \"$OUT\"\nexit 0\n".as_bytes();
            let (mut out, mut err) = (tokio::io::sink(), tokio::io::sink());
            inner(Some(&mut typed), Some(&mut out), Some(&mut err), None)
                .await
                .map(|_| heph::engine::TerminalUse::default())
        })
    });
    let shell = ShellTarget {
        addr: parse_addr("//pkg:local")?,
        terminal: Some(terminal),
    };
    let rs = cold.engine.new_state_with_shell(
        false,
        None,
        hcore::pending::Pending::new_counter(),
        Engine::DEFAULT_LOG_TAIL_LINES,
        None,
        Some(shell),
    );
    let (addr, opts) = (parse_addr("//pkg:over_local")?, ResultOptions::default());
    let run = Arc::clone(&cold.engine).result_addr(rs.clone(), &addr, OutputMatcher::None, &opts);
    tokio::time::timeout(std::time::Duration::from_secs(60), run).await??;
    drain(rs).await;
    assert_eq!(entered.load(Ordering::SeqCst), 1);
    Ok(())
}

/// D6: a credential's material is saved under a key made of its producer's
/// inputs, so hashes only read are checked before they are in it, also when
/// the store then has the material and the producer does not run.
#[tokio::test(flavor = "multi_thread")]
async fn a_producer_settles_before_its_key() -> anyhow::Result<()> {
    for (mode, runs) in [("inputs", 1), ("hashout", 2)] {
        let fleet = Fleet::of(mode)?;
        let cold = fleet.cold("x", &["//pkg:mid"]).await?;
        let cred = "//pkg:cred";
        assert_eq!(hashin_mode::acquire(&cold.engine, cred).await?, "t");
        assert_eq!(cold.runs(), 1, "{mode}");
        assert_eq!(hashin_mode::clean(&cold.engine, "//pkg:hp").await?, 1);
        let again = engine(cold.root.path(), &cold.knobs, Some(fleet.remote.path()))?;
        assert_eq!(hashin_mode::acquire(&again, cred).await?, "t");
        assert_eq!(cold.runs(), runs, "{mode}");
    }
    Ok(())
}

/// Dependents are keyed on the same real hashes as with `False`.
#[tokio::test(flavor = "multi_thread")]
async fn hashout_keys_a_dependent_as_false_does() -> anyhow::Result<()> {
    let remote = hcore::fsutil::tempdir()?;
    let mut keys = Vec::new();
    for mode in ["False", "\"hashout\"", "False, \"key_on\": \"inputs\""] {
        let machine = Machine::new(mode, remote.path())?;
        keys.push(machine.hashin("//pkg:over_fixed").await?);
    }
    let [off, hashout, inputs] = keys.as_slice() else {
        anyhow::bail!("three modes")
    };
    assert_eq!(hashout, off);
    assert_ne!(inputs, off, "\"inputs\" is keyed otherwise");
    Ok(())
}

/// `a` and `b` over it make something else on each machine. `plain` is over
/// neither, and not cached. `two` differs in the group `reads_x` leaves out.
const DIFFER: &str = r#"
target(name = "a", driver = "hostpaths", run = "echo $RANDOM$RANDOM$RANDOM > $OUT", out = "a.txt",
       cache = {"remote": "hashout"})
target(name = "b", driver = "hostpaths", deps = {"in": [":a"]},
       run = "cat $SRC_IN > $OUT; echo $RANDOM$RANDOM$RANDOM >> $OUT", out = "b.txt",
       cache = {"remote": "hashout"})
target(name = "side", driver = "hostpaths", deps = {"in": [":b"]}, run = "cat $SRC_IN > $OUT",
       out = "s.txt", cache = {"remote": False})
target(name = "plain", driver = "hostpaths", run = "echo plain > $OUT", out = "p.txt", cache = False)
target(name = "top", driver = "hostpaths", deps = {"in": [":side", ":plain"]},
       run = "cat $SRC_IN > $OUT", out = "t.txt", cache = False)
target(name = "two", driver = "hostpaths", run = "echo x > $OUT_X; echo $RANDOM$RANDOM$RANDOM > $OUT_Y",
       out = {"x": "x.txt", "y": "y.txt"}, cache = {"remote": "hashout"})
target(name = "reads_x", driver = "hostpaths", deps = {"in": [":two|x"]}, run = "cat $SRC_IN > $OUT",
       out = "rx.txt", cache = {"remote": False})
"#;

/// I3, I4: a chain that differs at both levels settles, and every target runs
/// once, the uncached one that no difference touches too.
#[tokio::test(flavor = "multi_thread")]
async fn settling_repeats_and_runs_each_target_once() -> anyhow::Result<()> {
    let remote = hcore::fsutil::tempdir()?;
    Machine::with(DIFFER, remote.path())?
        .run("//pkg:top", false)
        .await?;
    let cold = Machine::with(DIFFER, remote.path())?;
    assert_eq!(attempt(&cold.engine, "//pkg:top").await?, Ok(()));
    for name in ["a", "b", "side", "plain", "top"] {
        assert_eq!(cold.knobs.runs(name), 1, "{name}");
    }
    Ok(())
}

/// Each target writes what the file of its name in `@STORE@` holds, after its
/// inputs. `a` and `b` publish their hashes, `h` is an "inputs" one.
const VALUES: &str = r#"
def t(name, deps = [], cache = True):
    target(name = name, driver = "hostpaths", deps = {"in": deps}, out = name + ".txt", cache = cache,
           run = "touch @STORE@/started_" + name + "; while [ -e @STORE@/slow_" + name + " ]; do sleep 0.05; done; " +
                 "cat ${SRC_IN:-} @STORE@/" + name + " > $OUT")

t("a", cache = {"remote": "hashout"})
t("b", [":a"], cache = {"remote": "hashout"})
t("h", [":a"], cache = {"remote": False, "key_on": "inputs"})
t("mid", [":a"])
t("mid2", [":a"])
t("top", [":mid"])
t("over_b", [":b"])
t("over_h", [":h"])
t("pair", [":a", ":mid"])
t("c", cache = {"remote": "hashout"})
t("over_ac", [":a", ":c"])
"#;

/// Machines that share a remote and what each target makes, set per machine.
/// None declares a host path, so any target may upload its files.
struct Values {
    store: tempfile::TempDir,
    remote: hcore::fsutil::TempDir,
}

impl Values {
    fn new() -> anyhow::Result<Self> {
        let store = tempfile::tempdir()?;
        for name in [
            "a", "b", "h", "mid", "mid2", "top", "over_b", "over_h", "pair", "c", "over_ac",
        ] {
            std::fs::write(store.path().join(name), format!("{name}\n"))?;
        }
        Ok(Self {
            store,
            remote: hcore::fsutil::tempdir()?,
        })
    }

    /// An empty machine, on which `a` makes `a`.
    fn machine(&self, a: &str) -> anyhow::Result<Machine> {
        std::fs::write(self.store.path().join("a"), a)?;
        let build = VALUES.replace("@STORE@", &self.store.path().display().to_string());
        let root = hcore::fsutil::tempdir()?;
        write_pkg(root.path(), &build);
        let knobs = Knobs::new(vec![]);
        Ok(Machine {
            engine: engine(root.path(), &knobs, Some(self.remote.path()))?,
            knobs,
            _root: root,
        })
    }

    /// An empty machine, on which `a` makes "new". The remote has `addrs` from
    /// one where it made "old", as published.
    async fn differing(&self, addrs: &[&str]) -> anyhow::Result<Machine> {
        let warm = self.machine("old")?;
        for addr in addrs {
            warm.run(addr, false).await?;
        }
        self.machine("new")
    }
}

/// One request that asks for the files of each of `addrs` in turn.
async fn in_turn(machine: &Machine, addrs: &[&str]) -> anyhow::Result<()> {
    let rs = machine.engine.new_state();
    for addr in addrs {
        files_of(machine, &rs, addr).await?;
    }
    drain(rs).await;
    Ok(())
}

async fn files_of(
    machine: &Machine,
    rs: &Arc<heph::engine::request_state::RequestState>,
    addr: &str,
) -> anyhow::Result<()> {
    let (parsed, opts) = (parse_addr(addr)?, ResultOptions::default());
    let run =
        Arc::clone(&machine.engine).result_addr(Arc::clone(rs), &parsed, OutputMatcher::All, &opts);
    tokio::time::timeout(std::time::Duration::from_secs(60), run)
        .await
        .with_context(|| format!("{addr} hangs"))?
        .with_context(|| addr.to_owned())
        .map(drop)
}

/// Keyed again, a dependent is looked up again: another machine has it under
/// the real hashes, so it does not run. A hit under both keys is one outcome,
/// and one taken back by a miss is counted as such.
#[tokio::test(flavor = "multi_thread")]
async fn a_rekeyed_dependent_is_a_remote_hit() -> anyhow::Result<()> {
    use hcore::events::{BuildEventKind as K, CacheHitKind, CacheOutcomeKind as O};
    for (case, first, second, outcome, rebuilt) in [
        ("hit, hit", "//pkg:mid", "//pkg:mid", O::RemoteHit, 0),
        ("miss, hit", "//pkg:a", "//pkg:mid", O::RemoteHit, 0),
        ("hit, miss", "//pkg:mid", "//pkg:a", O::RemoteHit, 1),
        ("miss, miss", "//pkg:a", "//pkg:a", O::Miss, 0),
    ] {
        let values = Values::new()?;
        let other = values.differing(&[first]).await?;
        // The published hashes stay those of the first (D5).
        other.run(second, false).await?;
        let cold = values.machine("new")?;
        let ran = host_paths::run(&cold.engine, "//pkg:mid").await;
        ran.ok();
        assert_eq!(cold.knobs.runs("a"), 1, "{case}");
        let runs = usize::from(second == "//pkg:a");
        assert_eq!(cold.knobs.runs("mid"), runs, "{case}");
        assert_eq!(ran.outcomes("//pkg:mid"), [(outcome, None)], "{case}");
        let was = CacheHitKind::Remote;
        let taken = |e: &K| matches!(e, K::CacheHitRebuilt { addr, was: w } if addr == "//pkg:mid" && *w == was);
        assert_eq!(ran.count(taken), rebuilt, "{case}");
    }
    Ok(())
}

/// I4: keys made before another target of the request finds the difference are
/// checked and made again when their turn comes, over a cached dependent, over
/// a target whose own key it moves, and over an "inputs" one (H8). Nothing runs
/// twice, and the next request finds everything.
#[tokio::test(flavor = "multi_thread")]
async fn a_key_older_than_the_difference_is_recomputed() -> anyhow::Result<()> {
    let addrs = [
        "//pkg:mid",
        "//pkg:mid2",
        "//pkg:top",
        "//pkg:over_b",
        "//pkg:over_h",
    ];
    let values = Values::new()?;
    let cold = values
        .differing(&["//pkg:mid", "//pkg:mid2", "//pkg:b", "//pkg:h"])
        .await?;
    let rs = cold.engine.new_state();
    for addr in addrs {
        let parsed = parse_addr(addr)?;
        let meta = Arc::clone(&cold.engine).meta(rs.clone(), &parsed).await?;
        assert!(!meta.realize.is_empty(), "{addr}");
    }
    for name in ["a", "b", "h", "mid"] {
        assert_eq!(cold.knobs.runs(name), 0, "{name}");
    }
    for addr in addrs {
        files_of(&cold, &rs, addr).await?;
    }
    drain(rs).await;
    in_turn(&cold, &addrs).await?;
    for name in ["a", "b", "h", "mid", "mid2", "top", "over_b", "over_h"] {
        assert_eq!(cold.knobs.runs(name), 1, "{name}");
    }
    Ok(())
}

/// `gen`, written into the tree, over `d`, which is over `a`. Both publish
/// their hashes. `d` writes what `@STORE@/d` holds, whatever `a` made.
const GENERATED: &str = r#"
def t(name, run, deps = [], cache = True, codegen = None):
    target(name = name, driver = "hostpaths", deps = {"in": deps}, out = name + ".txt", cache = cache,
           run = run, codegen = codegen)

t("a", "cat @STORE@/a > $OUT", cache = {"remote": "hashout"})
t("d", "cat $SRC_IN > /dev/null; cat @STORE@/d > $OUT", [":a"], cache = {"remote": "hashout"})
t("gen", "cat $SRC_IN > $OUT", [":d"], codegen = "copy")
t("over_a", "cat $SRC_IN > $OUT", [":a"])
t("over_d", "cat $SRC_IN > $OUT", [":d"])
"#;

/// D8, E5: a generator writes its files again for each key it gets, without
/// running what that key only read, and also when it gets back to a key whose
/// files it wrote before another's: `d` was published as "one" over the old
/// `a` and as "two" over the new one, and makes "one" here.
#[tokio::test(flavor = "multi_thread")]
async fn a_rekeyed_generator_writes_again() -> anyhow::Result<()> {
    let (store, remote) = (tempfile::tempdir()?, hcore::fsutil::tempdir()?);
    let build = GENERATED.replace("@STORE@", &store.path().display().to_string());
    let machine = |a: &str, d: &str| -> anyhow::Result<Machine> {
        std::fs::write(store.path().join("a"), a)?;
        std::fs::write(store.path().join("d"), d)?;
        let root = hcore::fsutil::tempdir()?;
        write_pkg(root.path(), &build);
        // No host path, so that every target may upload its files.
        let knobs = Knobs::new(vec![]);
        Ok(Machine {
            engine: engine(root.path(), &knobs, Some(remote.path()))?,
            knobs,
            _root: root,
        })
    };
    machine("old", "one")?.run("//pkg:gen", false).await?;
    machine("new", "two")?.run("//pkg:gen", false).await?;

    let cold = machine("new", "one")?;
    let rs = cold.engine.new_state();
    let addr = parse_addr("//pkg:gen")?;
    for (generation, settle, want, runs) in [
        (0, None, "one", (0, 0)),
        (1, Some("//pkg:over_a"), "two", (1, 0)),
        (2, Some("//pkg:over_d"), "one", (1, 1)),
    ] {
        if let Some(settle) = settle {
            files_of(&cold, &rs, settle).await?;
        }
        let opts = ResultOptions::default();
        let hit = Arc::clone(&cold.engine).result_addr(
            Arc::clone(&rs),
            &addr,
            OutputMatcher::None,
            &opts,
        );
        tokio::time::timeout(std::time::Duration::from_secs(60), hit).await??;
        let written = std::fs::read_to_string(cold._root.path().join("pkg/gen.txt"))?;
        assert_eq!(written, want, "at {generation}");
        let ran = (cold.knobs.runs("a"), cold.knobs.runs("d"));
        assert_eq!(ran, runs, "at {generation}");
    }
    assert_eq!(cold.knobs.runs("gen"), 0, "want hits");
    drain(rs).await;
    Ok(())
}

/// H8: an "inputs" target passes on what it was keyed over. A difference below
/// it moves its own key, and so its dependents', whichever is asked for.
#[tokio::test(flavor = "multi_thread")]
async fn a_chain_of_modes_rekeys() -> anyhow::Result<()> {
    for warm in ["//pkg:h", "//pkg:over_h"] {
        let values = Values::new()?;
        let cold = values.differing(&[warm]).await?;
        let before = cold.hashin("//pkg:over_h").await?;
        assert_eq!(cold.knobs.runs("a"), 0, "{warm}");
        in_turn(&cold, &["//pkg:over_h"]).await?;
        assert_ne!(cold.hashin("//pkg:over_h").await?, before, "{warm}");
        for name in ["a", "h", "over_h"] {
            assert_eq!(cold.knobs.runs(name), 1, "{warm}: {name}");
        }
    }
    Ok(())
}

/// One warning, for the target whose published hashes are wrong, however many
/// dependents find out. `b`, published under a key it does not have here, was
/// not shown wrong.
#[tokio::test]
async fn a_difference_is_one_warning() -> anyhow::Result<()> {
    let values = Values::new()?;
    let cold = values.differing(&["//pkg:b"]).await?;
    let addrs = ["//pkg:over_b", "//pkg:mid", "//pkg:mid2"];
    let (res, said) = differences(in_turn(&cold, &addrs)).await;
    res?;
    let [line] = said.as_slice() else {
        panic!("want one warning, got {said:?}")
    };
    for part in [
        "addr=//pkg:a",
        "changed=output|",
        "The build goes on",
        "`heph run --force //pkg:a`",
        "`cache = {\"remote\": False}`",
    ] {
        assert!(line.contains(part), "{part}: {line}");
    }
    Ok(())
}

/// A target that runs because no published hashes could be used says why, once
/// however many dependents ask, and which caches were asked. Nothing is said
/// of one whose hashes were read, nor of the targets of other modes.
#[tokio::test]
async fn a_run_for_want_of_published_hashes_says_why() -> anyhow::Result<()> {
    type Spoil = fn(&Path) -> std::io::Result<()>;
    let keep: Spoil = |_| Ok(());
    let rows: [(&str, bool, Spoil, Option<&str>); 4] = [
        ("published", true, keep, None),
        (
            "none found",
            true,
            |object| std::fs::remove_file(object),
            Some(r#"reason="none found" asked="shared" unreadable="""#),
        ),
        (
            "unreadable",
            true,
            |object| std::fs::write(object, "junk"),
            Some(r#"reason="unreadable" asked="shared" unreadable="shared""#),
        ),
        (
            "no remote",
            false,
            keep,
            Some(r#"reason="no remote cache that can be read" asked="" unreadable="""#),
        ),
    ];
    let debug = tracing_subscriber::filter::LevelFilter::DEBUG;
    for (case, readable, spoil, want) in rows {
        let fleet = Fleet::of("hashout")?;
        let cold = fleet.cold("x", &["//pkg:mid"]).await?;
        spoil(&object_of(fleet.remote.path(), "hp")?)?;
        let engine = match readable {
            true => Arc::clone(&cold.engine),
            false => engine(cold.root.path(), &cold.knobs, None)?,
        };
        let rs = engine.new_state();
        let both = async {
            for addr in ["//pkg:mid", "//pkg:mid", "//pkg:hp"] {
                let (addr, opts) = (parse_addr(addr)?, ResultOptions::default());
                let result = Arc::clone(&engine);
                result
                    .result_addr(rs.clone(), &addr, OutputMatcher::None, &opts)
                    .await?;
            }
            anyhow::Ok(())
        };
        let (res, log) = crate::codegen_index_write::capture_logs(debug, both).await;
        res?;
        drain(rs).await;
        let said: Vec<_> = log
            .lines()
            .filter(|l| l.contains("no published ones could be used"))
            .collect();
        match (want, said.as_slice()) {
            (None, []) => {}
            (Some(want), [line]) => {
                assert!(line.contains(want), "{case}: {line}");
                assert!(line.contains("DEBUG"), "{case}: {line}");
                assert!(line.contains("addr=//pkg:hp"), "{case}: {line}");
            }
            _ => panic!("{case}: {said:?}"),
        }
    }
    Ok(())
}

/// What `result` holds, its files one after the other.
pub(crate) fn text_of(result: &heph::engine::EResult) -> anyhow::Result<String> {
    let mut text = String::new();
    for artifact in &result.artifacts {
        for entry in artifact.walk()? {
            if let heph::hartifactcontent::WalkEntryKind::File { mut data, .. } = entry?.kind {
                data.read_to_string(&mut text)?;
            }
        }
    }
    Ok(text)
}

/// I4: one dependent keyed again twice. `b` was published over the old `a`, and
/// by another machine over the new one, where it made something else than here:
/// `a` differs first, and `b` does under the key that gives it. `mid` finds
/// `a`'s: asked for alone, `over_b` would run `a` and `b` for its first key, and
/// read nothing for its second.
#[tokio::test]
async fn a_dependent_is_keyed_again_for_each_difference() -> anyhow::Result<()> {
    let values = Values::new()?;
    let b = values.store.path().join("b");
    let ours = std::fs::read(&b)?;
    values.machine("old")?.run("//pkg:b", false).await?;
    std::fs::write(&b, "other b\n")?;
    values.machine("new")?.run("//pkg:b", false).await?;
    std::fs::write(&b, ours)?;

    let cold = values.machine("new")?;
    let rs = cold.engine.new_state();
    let (addr, opts) = (parse_addr("//pkg:over_b")?, ResultOptions::default());
    let key = async || -> anyhow::Result<String> {
        let meta = Arc::clone(&cold.engine).meta(rs.clone(), &addr).await?;
        Ok(meta.hashin)
    };
    let run = async {
        let mut keys = vec![key().await?];
        files_of(&cold, &rs, "//pkg:mid").await?;
        keys.push(key().await?);
        assert_eq!(cold.knobs.runs("b"), 0, "want its published hashes read");
        let files =
            Arc::clone(&cold.engine).result_addr(rs.clone(), &addr, OutputMatcher::All, &opts);
        let files = tokio::time::timeout(std::time::Duration::from_secs(60), files);
        let text = text_of(&*files.await.context("over_b hangs")??)?;
        keys.push(key().await?);
        anyhow::Ok((text, keys))
    };
    let (res, said) = differences(run).await;
    let (text, keys) = res?;
    drain(rs).await;
    assert_eq!(text, "newb\nover_b\n");
    let distinct: BTreeSet<_> = keys.iter().collect();
    assert_eq!(distinct.len(), 3, "want three keys, got {keys:?}");
    for name in ["a", "b", "mid", "over_b"] {
        assert_eq!(cold.knobs.runs(name), 1, "{name}");
    }
    let [first, second] = said.as_slice() else {
        panic!("want two warnings, got {said:?}")
    };
    assert!(first.contains("addr=//pkg:a "), "{first}");
    assert!(second.contains("addr=//pkg:b "), "{second}");
    Ok(())
}

/// Two processes on one home, one forcing `a` and `top` and one that keyed
/// `top` on the wrong hashes of `a`: neither waits for the other for good, and
/// both get what `a` makes here.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_request_beside_one_that_settles() -> anyhow::Result<()> {
    let limit = std::time::Duration::from_secs(60);
    let values = Values::new()?;
    let cold = values.differing(&["//pkg:mid"]).await?;
    let other = engine(cold._root.path(), &cold.knobs, Some(values.remote.path()))?;
    let top = parse_addr("//pkg:top")?;

    // Keyed before the forced run can publish the real hashes.
    let plain_rs = cold.engine.new_state();
    let meta = Arc::clone(&cold.engine).meta(plain_rs.clone(), &top);
    assert!(!meta.await?.realize.is_empty(), "want published hashes");
    let settles = async {
        let opts = ResultOptions::default();
        let run =
            Arc::clone(&cold.engine).result_addr(plain_rs.clone(), &top, OutputMatcher::All, &opts);
        let res = tokio::time::timeout(limit, run)
            .await
            .context("the plain request hangs")??;
        text_of(&res)
    };
    let forced_rs = other.new_state();
    let forces = async {
        let both = Matcher::Or(vec![
            Matcher::Addr(parse_addr("//pkg:a")?),
            Matcher::Addr(top.clone()),
        ]);
        let opts = ResultOptions {
            force: true,
            ..Default::default()
        };
        let run = Arc::clone(&other).result(forced_rs.clone(), &both, OutputMatcher::All, &opts);
        let res = tokio::time::timeout(limit, run)
            .await
            .context("the forced request hangs")??;
        let texts: anyhow::Result<Vec<_>> = res.ok.iter().map(|r| text_of(r)).collect();
        let mut texts = texts?;
        texts.sort();
        anyhow::Ok(texts)
    };
    let (settled, forced) = tokio::join!(settles, forces);
    let real = "newmid\ntop\n";
    assert_eq!(settled?, real);
    assert_eq!(forced?, ["new", real]);
    drain(plain_rs).await;
    drain(forced_rs).await;
    // `mid` is not forced, and has one key here. The forced request runs `a`
    // and `top` whatever is cached; the other may have run each before.
    assert_eq!(cold.knobs.runs("mid"), 1);
    for name in ["a", "top"] {
        let runs = cold.knobs.runs(name);
        assert!((1..=2).contains(&runs), "{name} ran {runs} times");
    }
    Ok(())
}

/// Two requests of one process and one of another, on one home, that find the
/// difference at once: each settles its own keys, and nothing runs twice.
#[tokio::test(flavor = "multi_thread")]
async fn requests_settling_at_once_run_each_target_once() -> anyhow::Result<()> {
    let values = Values::new()?;
    let cold = values.differing(&["//pkg:mid", "//pkg:b"]).await?;
    let other = Machine {
        engine: engine(cold._root.path(), &cold.knobs, Some(values.remote.path()))?,
        knobs: Arc::clone(&cold.knobs),
        _root: hcore::fsutil::tempdir()?,
    };
    let (a, b, c) = tokio::join!(
        in_turn(&cold, &["//pkg:top", "//pkg:over_b"]),
        in_turn(&cold, &["//pkg:over_b", "//pkg:top"]),
        in_turn(&other, &["//pkg:top", "//pkg:over_b"]),
    );
    a?;
    b?;
    c?;
    for name in ["a", "b", "mid", "top", "over_b"] {
        assert_eq!(cold.knobs.runs(name), 1, "{name}");
    }
    Ok(())
}

/// Cancelled while the target runs that will differ, or while the dependent
/// keyed again does: no failure is recorded, and the next request, on the same
/// home, builds all of it.
#[tokio::test(flavor = "multi_thread")]
async fn cancelled_while_settling() -> anyhow::Result<()> {
    for during in ["a", "mid"] {
        let values = Values::new()?;
        let cold = values.differing(&["//pkg:mid"]).await?;
        let path = |what: &str| values.store.path().join(format!("{what}_{during}"));
        std::fs::remove_file(path("started"))?;
        std::fs::write(path("slow"), b"")?;
        let rs = cold.engine.new_state();
        let cancel = async {
            while !path("started").exists() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            rs.ctoken().cancel();
        };
        let (res, ()) = tokio::join!(files_of(&cold, &rs, "//pkg:top"), cancel);
        assert!(res.is_err(), "{during}: the cancelled run finished");
        assert!(rs.take_failures().is_empty(), "{during}");
        drain(rs).await;
        std::fs::remove_file(path("slow"))?;
        assert_eq!(attempt(&cold.engine, "//pkg:top").await?, Ok(()));
        assert_eq!(cold.knobs.runs("top"), 1, "{during}");
    }
    Ok(())
}

/// `heph run` of a selection, then the files of each of `then` on the same
/// request: whether the selection resolved, and every event.
async fn select(
    engine: &Arc<Engine>,
    matcher: &Matcher,
    outputs: OutputMatcher,
    opts: ResultOptions,
    then: &[&str],
) -> anyhow::Result<(bool, Vec<K>)> {
    let limit = std::time::Duration::from_secs(60);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = engine.new_state_with_events(true, Some(tx));
    let run = Arc::clone(engine).result(rs.clone(), matcher, outputs, &opts);
    let resolved = tokio::time::timeout(limit, run).await?.is_ok();
    for addr in then {
        let (addr, opts) = (parse_addr(addr)?, ResultOptions::default());
        let files = Arc::clone(engine).result_addr(rs.clone(), &addr, OutputMatcher::All, &opts);
        tokio::time::timeout(limit, files).await??;
    }
    drain(rs).await;
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event.kind);
    }
    Ok((resolved, events))
}

/// Keep-going: `a` differs, and `c` fails, realized for the first key of
/// `over_ac`. Its next one is a hit that needs no files of `c`, so it succeeds,
/// and the run still reports `c`, which ran and failed, as any other failure.
/// The run after it is a hit from the start, and runs nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_beside_a_difference_is_reported() -> anyhow::Result<()> {
    let values = Values::new()?;
    let old = values.machine("old")?;
    old.run("//pkg:a", false).await?;
    values.machine("new")?.run("//pkg:over_ac", false).await?;
    let cold = values.machine("new")?;
    // What `c` prints.
    std::fs::remove_file(values.store.path().join("c"))?;

    let over_ac = Matcher::Addr(parse_addr("//pkg:over_ac")?);
    let ran = run_json(&cold.engine, &over_ac, &["--json"], None).await;
    ran.res.as_ref().map_err(|e| anyhow::anyhow!("{e:#}"))?;
    assert_eq!(ran.entry("//pkg:over_ac")["outcome"], "cached");
    let c = ran.entry("//pkg:c");
    assert_eq!(
        (&c["outcome"], &c["selected"]),
        (&"failed".into(), &false.into())
    );
    // What makes the run exit 1.
    assert_eq!(ran.box_count(), 1, "{}", ran.boxes);
    assert_eq!(cold.knobs.runs("over_ac"), 0);

    let ran = run_json(&cold.engine, &over_ac, &["--json"], None).await;
    assert_eq!(ran.entry("//pkg:over_ac")["outcome"], "cached");
    assert_eq!((ran.entries.len(), ran.box_count()), (1, 0));
    assert_eq!((cold.knobs.runs("a"), cold.knobs.runs("c")), (1, 1));
    Ok(())
}

/// How `addr` counts: each outcome announced, and each hit taken back.
pub(crate) fn counted(events: &[K], addr: &str) -> Vec<String> {
    let of = |e: &K| match e {
        K::CacheOutcome {
            addr: a, outcome, ..
        } if a == addr => Some(format!("{outcome:?}")),
        K::CacheHitRebuilt { addr: a, was } if a == addr => Some(format!("not {was:?}")),
        _ => None,
    };
    events.iter().filter_map(of).collect()
}

/// I8: matched by a pattern, its published hashes are a hit, from the remote
/// and then from the copy kept here. Named, forced or asked for files it runs,
/// as it does without a usable object, and as it does when a dependent needs
/// its files later in the request: the hit is then taken back.
#[tokio::test(flavor = "multi_thread")]
async fn named_and_forced_deps_run() -> anyhow::Result<()> {
    let hp = parse_addr("//pkg:hp")?;
    let pattern = || Matcher::Driver("hostpaths".to_owned());
    let groups = || Matcher::Label("groups".to_owned());
    let named = Matcher::Or(vec![pattern(), Matcher::Addr(hp.clone())]);
    let both = Matcher::And(vec![pattern(), Matcher::Addr(hp)]);
    let plain = ResultOptions::default;
    let forced = || ResultOptions {
        force: true,
        ..Default::default()
    };
    let no_scratch = || ResultOptions {
        no_scratch: true,
        ..Default::default()
    };
    let (none, all) = (OutputMatcher::None, OutputMatcher::All);
    let good = true;
    for (case, matcher, outputs, opts, usable, then, runs, want) in [
        (
            "pattern",
            pattern(),
            &none,
            plain(),
            good,
            vec![],
            0,
            vec!["RemoteHit"],
        ),
        (
            "named",
            named,
            &none,
            plain(),
            good,
            vec![],
            1,
            vec!["Miss"],
        ),
        (
            "narrowed",
            both,
            &none,
            plain(),
            good,
            vec![],
            1,
            vec!["Miss"],
        ),
        (
            "files",
            pattern(),
            &all,
            plain(),
            good,
            vec![],
            1,
            vec!["Miss"],
        ),
        (
            "unusable",
            pattern(),
            &none,
            plain(),
            false,
            vec![],
            1,
            vec!["Miss"],
        ),
        (
            "needed later",
            pattern(),
            &none,
            plain(),
            good,
            vec!["//pkg:mid"],
            1,
            vec!["RemoteHit", "not Remote"],
        ),
        // A forced run looks nothing up, so it has no outcome.
        (
            "forced",
            pattern(),
            &none,
            forced(),
            good,
            vec![],
            1,
            vec![],
        ),
        // Twice in a group, once in one nested there.
        (
            "in a group",
            groups(),
            &none,
            plain(),
            good,
            vec![],
            0,
            vec!["RemoteHit"],
        ),
        (
            "beside its group",
            Matcher::Or(vec![pattern(), groups()]),
            &none,
            plain(),
            good,
            vec![],
            0,
            vec!["RemoteHit"],
        ),
        (
            "in a group, needed later",
            groups(),
            &none,
            plain(),
            good,
            vec!["//pkg:mid"],
            1,
            vec!["RemoteHit", "not Remote"],
        ),
        (
            "in a named group",
            Matcher::Or(vec![groups(), Matcher::Addr(parse_addr("//pkg:nested")?)]),
            &none,
            plain(),
            good,
            vec![],
            1,
            vec!["Miss"],
        ),
        (
            "in a group, files",
            groups(),
            &all,
            plain(),
            good,
            vec![],
            1,
            vec!["Miss"],
        ),
        (
            "in a group, unusable",
            groups(),
            &none,
            plain(),
            false,
            vec![],
            1,
            vec!["Miss"],
        ),
        // The selection has the group alone.
        (
            "in a forced group",
            groups(),
            &none,
            forced(),
            good,
            vec![],
            1,
            vec![],
        ),
        // As a forced one: it runs the members, whatever is published.
        (
            "in a group, no scratch",
            groups(),
            &none,
            no_scratch(),
            good,
            vec![],
            1,
            vec![],
        ),
    ] {
        let fleet = Fleet::of("hashout")?;
        let cold = fleet.cold("x", &["//pkg:mid"]).await?;
        if !usable {
            std::fs::write(object_of(fleet.remote.path(), "hp")?, b"junk")?;
        }
        let ran = select(&cold.engine, &matcher, outputs.clone(), opts, &then).await?;
        assert!(ran.0, "{case}");
        assert_eq!(cold.runs(), runs, "{case}");
        assert_eq!(counted(&ran.1, "//pkg:hp"), want, "{case}");
        if case == "pattern" {
            let ends = |e: &&K| matches!(e, K::ResultEnd { addr, error: None, .. } if addr.format() == "//pkg:hp");
            assert_eq!(ran.1.iter().filter(ends).count(), 1);
            let (_, again) = select(&cold.engine, &matcher, none.clone(), plain(), &[]).await?;
            assert_eq!(cold.runs(), 0);
            assert_eq!(counted(&again, "//pkg:hp"), ["LocalHit"]);
        }
    }
    Ok(())
}

/// A group that asks its member for an output it does not have fails, though
/// the member's hashes are published.
#[tokio::test(flavor = "multi_thread")]
async fn a_missing_output_in_a_group_is_no_hit() -> anyhow::Result<()> {
    let fleet = Fleet::of("hashout")?;
    let cold = fleet.cold("x", &["//pkg:mid"]).await?;
    let matcher = Matcher::Label("no_output".to_owned());
    let opts = ResultOptions::default();
    let (ok, events) = select(&cold.engine, &matcher, OutputMatcher::None, opts, &[]).await?;
    assert!(!ok);
    assert_eq!(counted(&events, "//pkg:hp"), Vec::<String>::new());
    Ok(())
}

/// `pub` publishes its hashes over `gen`, which writes to the tree.
const FROZEN: &str = r#"
target(name = "gen", driver = "bash", run = "echo gen > $OUT", out = "gen.txt", codegen = "copy")
target(name = "pub", driver = "hostpaths", deps = {"in": [":gen"]}, run = "cat $SRC_IN > $OUT",
       out = "pub.txt", cache = {"remote": "hashout"})
"#;

/// Making the key of a target a pattern matched builds what it is over, and
/// `--frozen` holds for that too: the tree is checked, not written.
#[tokio::test(flavor = "multi_thread")]
async fn a_frozen_pattern_writes_nothing() -> anyhow::Result<()> {
    let remote = hcore::fsutil::tempdir()?;
    Machine::with(FROZEN, remote.path())?
        .run("//pkg:pub", false)
        .await?;
    for frozen in [true, false] {
        let cold = Machine::with(FROZEN, remote.path())?;
        let opts = ResultOptions {
            frozen,
            ..Default::default()
        };
        let pattern = Matcher::Driver("hostpaths".to_owned());
        let (ok, _) = select(&cold.engine, &pattern, OutputMatcher::None, opts, &[]).await?;
        assert_eq!(ok, !frozen);
        let written = cold._root.path().join("pkg/gen.txt").exists();
        assert_eq!(written, !frozen, "frozen: {frozen}");
        assert_eq!(cold.knobs.runs("pub"), 0, "frozen: {frozen}");
    }
    Ok(())
}

/// `uses` stages `slow` without being keyed on it, so nothing looked up its
/// published hashes before it runs, which it does while `@STORE@/slow` exists.
const RUNNING: &str = r#"
target(name = "slow", driver = "hostpaths", out = "s.txt", cache = {"remote": "hashout"},
       run = "touch @STORE@/started; while [ -e @STORE@/slow ]; do sleep 0.05; done; echo s > $OUT")
target(name = "uses", driver = "bash", runtime_deps = [":slow"], run = "echo u > $OUT", out = "u.txt",
       cache = False)
"#;

/// A target this request already runs is no hit: the selection waits for the
/// run, and it stays the one miss it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_running_target_is_no_hit() -> anyhow::Result<()> {
    let (store, remote) = (tempfile::tempdir()?, hcore::fsutil::tempdir()?);
    let build = RUNNING.replace("@STORE@", &store.path().display().to_string());
    Machine::with(&build, remote.path())?
        .run("//pkg:slow", false)
        .await?;
    let cold = Machine::with(&build, remote.path())?;
    let (started, slow) = (store.path().join("started"), store.path().join("slow"));
    std::fs::remove_file(&started)?;
    std::fs::write(&slow, b"")?;

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let rs = cold.engine.new_state_with_events(true, Some(tx));
    let (uses, opts) = (parse_addr("//pkg:uses")?, ResultOptions::default());
    let run = Arc::clone(&cold.engine).result_addr(rs.clone(), &uses, OutputMatcher::All, &opts);
    let pattern = Matcher::Driver("hostpaths".to_owned());
    let select = async {
        while !started.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let selected =
            Arc::clone(&cold.engine).result(rs.clone(), &pattern, OutputMatcher::None, &opts);
        tokio::pin!(selected);
        // Long enough for a lookup in a directory to have answered.
        let early = std::time::Duration::from_millis(500);
        let early = tokio::time::timeout(early, &mut selected).await.is_ok();
        std::fs::remove_file(&slow)?;
        if !early {
            selected.await?;
        }
        anyhow::Ok(early)
    };
    let both = async { tokio::join!(run, select) };
    let (ran, early) = tokio::time::timeout(std::time::Duration::from_secs(60), both).await?;
    ran?;
    assert!(!early?, "the selection did not wait for the run");
    drain(rs).await;
    let mut events = Vec::new();
    while let Ok(event) = rx.try_recv() {
        events.push(event.kind);
    }
    assert_eq!(counted(&events, "//pkg:slow"), ["Miss"]);
    assert_eq!(cold.knobs.runs("slow"), 1);
    Ok(())
}

/// `heph run --json` names the remote cache whose published hashes a target is
/// a hit on, and none for the copy of them kept here.
#[tokio::test(flavor = "multi_thread")]
async fn json_names_the_cache_that_had_the_hashes() -> anyhow::Result<()> {
    const ONE: &str = r#"
target(name = "a", driver = "hostpaths", run = "echo a > $OUT", out = "a.txt",
       cache = {"remote": "hashout"})
"#;
    let remote = hcore::fsutil::tempdir()?;
    let warm = Machine::with(ONE, remote.path())?;
    warm.run("//pkg:a", false).await?;
    let cold = Machine::with(ONE, remote.path())?;
    let pattern = Matcher::Driver("hostpaths".to_owned());
    for (cache, remote) in [
        ("remote", serde_json::json!("shared")),
        ("local", serde_json::Value::Null),
    ] {
        let ran = run_json(&cold.engine, &pattern, &["--json"], None).await;
        ran.res?;
        assert_eq!(ran.entries.len(), 1, "{:?}", ran.entries);
        let entry = &ran.entries[0];
        assert_eq!(entry["addr"], "//pkg:a", "{entry}");
        assert_eq!(entry["outcome"], "cached", "{entry}");
        assert_eq!(entry["cache"], cache, "{entry}");
        assert_eq!(entry["remote"], remote, "{entry}");
    }
    assert_eq!(cold.knobs.runs("a"), 0);
    Ok(())
}

/// The key of `addr`, and per input its address and where `heph inspect hashin
/// --inputs` says its hashes came from.
async fn origins(
    machine: &Machine,
    addr: &str,
) -> anyhow::Result<(String, Vec<(String, serde_json::Value)>)> {
    let rs = machine.engine.new_state();
    let report = Arc::clone(&machine.engine)
        .key_report(rs.clone(), &parse_addr(addr)?)
        .await?;
    drain(rs).await;
    let inputs = report.inputs.iter();
    let inputs = inputs.map(|r| Ok((r.addr.format(), serde_json::to_value(r.hashes_from)?)));
    Ok((report.hashin, inputs.collect::<anyhow::Result<_>>()?))
}

/// D9: each source of a "hashout" dep's hashes has its name, and any other dep
/// has none. Published hashes are read without running it, so an explanation
/// costs no more than the hit it explains.
#[tokio::test(flavor = "multi_thread")]
async fn inspect_says_where_hashes_came_from() -> anyhow::Result<()> {
    let of = |from: &str| vec![("//pkg:a".to_owned(), serde_json::json!(from))];
    let values = Values::new()?;
    let cold = values.differing(&["//pkg:mid"]).await?;
    for _ in 0..2 {
        assert_eq!(origins(&cold, "//pkg:mid").await?.1, of("published"));
        assert_eq!(cold.knobs.runs("a"), 0, "explaining a key ran it");
    }
    cold.run("//pkg:a", false).await?;
    assert_eq!(origins(&cold, "//pkg:mid").await?.1, of("local"));

    let values = Values::new()?;
    let nothing_published = values.machine("a")?;
    let found = origins(&nothing_published, "//pkg:mid").await?;
    assert_eq!(found.1, of("run"));
    let mid = vec![("//pkg:mid".to_owned(), serde_json::Value::Null)];
    assert_eq!(origins(&nothing_published, "//pkg:top").await?.1, mid);
    Ok(())
}

/// D9: another input that has to run shows the published hashes to be wrong
/// halfway: the key and its records are those a later request finds.
#[tokio::test(flavor = "multi_thread")]
async fn inspect_reports_one_key_when_hashes_differ_halfway() -> anyhow::Result<()> {
    let values = Values::new()?;
    let cold = values.differing(&["//pkg:a"]).await?;
    let (hashin, inputs) = origins(&cold, "//pkg:pair").await?;
    assert_eq!(cold.knobs.runs("a"), 1);
    let want = [
        ("//pkg:a".to_owned(), serde_json::json!("run")),
        ("//pkg:mid".to_owned(), serde_json::Value::Null),
    ];
    assert_eq!(inputs, want);
    assert_eq!(hashin, cold.hashin("//pkg:pair").await?);
    Ok(())
}

/// D9: whatever reports a key alone reports the one a later request finds
/// too: `current_meta` (`heph inspect hashin`), `heph query --fields hashin`
/// and `heph log --current`, whose refusal quotes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_reported_key_is_made_again_when_hashes_differ_halfway() -> anyhow::Result<()> {
    use heph::commands::{log, query};
    let pair = parse_addr("//pkg:pair")?;
    let mut wrong = Vec::new();
    for from in ["current_meta", "query", "log"] {
        let values = Values::new()?;
        let cold = values.differing(&["//pkg:a"]).await?;
        let rs = cold.engine.new_state();
        let said = match from {
            "current_meta" => {
                let meta = Arc::clone(&cold.engine).current_meta(rs.clone(), &pair);
                meta.await?.hashin
            }
            "query" => {
                let out = output::JsonArgs::<query::QueryRow>::try_parse_from([
                    "--fields",
                    "addr,hashin",
                ])?;
                let mut buf = Vec::new();
                let mut list = out
                    .printer_to(&mut buf, output::Style::Compact)
                    .start_list()?;
                let addrs = futures::stream::iter([Ok(pair.clone())]);
                query::push_json_rows(&cold.engine, &rs, &out, false, addrs, &mut list).await?;
                list.finish(&output::never_cancelled)?;
                String::from_utf8(buf)?
            }
            _ => {
                let mut err = tempfile::tempfile()?;
                let req = log::Request {
                    current: true,
                    ..Default::default()
                };
                let opts = heph::engine::LogOptions::default();
                let sink = std::io::sink();
                log::show(&cold.engine, &rs, &pair, req, opts, sink, err.try_clone()?).await?;
                std::io::Seek::rewind(&mut err)?;
                let mut said = String::new();
                err.read_to_string(&mut said)?;
                said
            }
        };
        drain(rs).await;
        assert_eq!(cold.knobs.runs("a"), 1, "{from}");
        let later = cold.hashin("//pkg:pair").await?;
        if !said.contains(&later) {
            wrong.push(format!("{from}: {said}, later {later}"));
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    Ok(())
}

/// A difference in a group the dependent does not read gives it the same key
/// again: it then runs, once.
#[tokio::test(flavor = "multi_thread")]
async fn a_difference_in_an_unread_group_keeps_the_key() -> anyhow::Result<()> {
    let remote = hcore::fsutil::tempdir()?;
    Machine::with(DIFFER, remote.path())?
        .run("//pkg:two", false)
        .await?;
    let cold = Machine::with(DIFFER, remote.path())?;
    let before = cold.hashin("//pkg:reads_x").await?;
    assert_eq!(cold.knobs.runs("two"), 0);
    assert_eq!(attempt(&cold.engine, "//pkg:reads_x").await?, Ok(()));
    assert_eq!(cold.knobs.runs("two"), 1);
    assert_eq!(cold.knobs.runs("reads_x"), 1);
    assert_eq!(cold.hashin("//pkg:reads_x").await?, before);
    Ok(())
}
