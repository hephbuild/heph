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
use anyhow::Context as _;
use heph::engine::{Engine, OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use std::collections::BTreeMap;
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
fn objects(remote: &Path) -> anyhow::Result<BTreeMap<String, Vec<u8>>> {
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

/// `a` and `b` over it publish their hashes, `h` over `a` is a "hashin" one.
const CHAIN: &str = r#"
target(name = "a", driver = "hostpaths", run = "echo a > $OUT", out = "a.txt",
       cache = {"remote": "hashout"})
target(name = "b", driver = "hostpaths", deps = {"in": [":a"]}, run = "cat $SRC_IN > $OUT",
       out = "b.txt", cache = {"remote": "hashout"})
target(name = "h", driver = "hostpaths", deps = {"in": [":a"]}, run = "cat $SRC_IN > $OUT",
       out = "h.txt", cache = {"remote": "hashin"})
target(name = "over_b", driver = "bash", deps = {"in": [":b"]}, run = "cat $SRC_IN > $OUT", out = "ob.txt")
target(name = "top", driver = "bash", deps = {"in": [":over_b"]}, run = "cat $SRC_IN > $OUT", out = "t.txt")
target(name = "over_h", driver = "bash", deps = {"in": [":h"]}, run = "cat $SRC_IN > $OUT", out = "oh.txt")
"#;

/// The read set is transitive: through a cached dep, through another target
/// whose hashes were read, and through a "hashin" one (H8). Each entry has the
/// hashes the key used, and none for a "hashin" target.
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
/// keyed on what that made, whatever was published.
#[tokio::test(flavor = "multi_thread")]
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
    let res = tokio::time::timeout(std::time::Duration::from_secs(60), run).await?;
    let failures = rs.take_failures();
    drain(rs).await;
    let failed: Vec<_> = failures
        .iter()
        .map(|f| crate::common::failure_text(f))
        .collect();
    assert_eq!(failed, Vec::<String>::new());
    assert_eq!(res?.ok.len(), 2);
    assert_eq!(cold.runs(), 1);
    Ok(())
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
    for (mode, runs) in [("hashin", 1), ("hashout", 2)] {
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
    for mode in ["False", "\"hashout\"", "\"hashin\""] {
        let machine = Machine::new(mode, remote.path())?;
        keys.push(machine.hashin("//pkg:over_fixed").await?);
    }
    let [off, hashout, hashin] = keys.as_slice() else {
        anyhow::bail!("three modes")
    };
    assert_eq!(hashout, off);
    assert_ne!(hashin, off, "\"hashin\" is keyed otherwise");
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
