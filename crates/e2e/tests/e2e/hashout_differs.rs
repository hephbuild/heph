//! `cache.remote = "hashout"` when a target makes something else here than what
//! is published for it (spec "published output hashes", I2), for every way its
//! content is used besides a dependent's files, which [`hashout_mode`] has. The
//! content is `old` or `new`, so what is made of it says which hashes it
//! rests on.
//!
//! [`hashout_mode`]: super::hashout_mode

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

use crate::common::drain;
use crate::hashin_mode::{Machine, acquire, key, request, resolve};
use crate::hashout_mode::objects;
use crate::host_paths::{Knobs, engine, write_pkg};
use anyhow::Context as _;
use heph::engine::{OutputMatcher, ResultOptions};
use heph::htaddr::parse_addr;
use std::path::Path;
use std::sync::Arc;

/// `a` publishes its hashes and makes what `@STORE@/a` holds. The rest passes
/// it on, `mid` and `support` from the cache.
const BUILD: &str = r#"
def t(name, run, deps = [], **kwargs):
    target(name = name, driver = "hostpaths", deps = {"in": deps}, run = run, **kwargs)

def producer(name, deps):
    t("fetch_" + name, "echo x >> @STORE@/fetched; printf '{\"token\":\"%s\"}' $(cat $SRC_IN) > $OUT_CREDENTIAL",
      deps, out = {"credential": "cred.json"}, cache = False)
    credential("cred_" + name, ":fetch_" + name)

def credential(name, source):
    target(name = name, driver = "auth.credential", sources = [source], ttl = "1h",
           present = {"env": {"T": "${token}"}})

t("a", "cat @STORE@/a > $OUT", out = "a.txt", cache = {"remote": "hashout"})
t("mid", "cat $SRC_IN > $OUT", [":a"], out = "mid.txt")
t("uncached", "cat $SRC_IN > $OUT", [":a"], out = "uncached.txt", cache = False)
t("support", "cat $SRC_IN > s.txt", [":a"], support_files = ["s.txt"])

producer("direct", [":a"])
producer("mid", [":mid"])
producer("uncached", [":uncached"])

t("cli_out", """cat > $OUT <<EOF
#!/bin/sh
echo '{"t":"$(cat $SRC_IN)"}'
EOF
chmod +x $OUT""", [":a"], out = "cli_out")
t("cli_support", """cat > $OUT <<'EOF'
#!/bin/sh
printf '{"t":"%s"}' "$(cat ../tools/pkg/s.txt)"
EOF
chmod +x $OUT""", out = "cli_support", transitive = {"tools": [":support"]})
credential("cred_tool_out", heph.auth.exec(["cli_out"], fields = {"token": "t"}, tools = [":cli_out"]))
credential("cred_tool_support",
           heph.auth.exec(["cli_support"], fields = {"token": "t"}, tools = [":cli_support"]))

t("ep_out", "cat $SRC_IN > @STORE@/seen", [":mid"], entrypoint = True)
t("ep_support", "cat $WORKSPACE_ROOT/pkg/s.txt > @STORE@/seen", [":support"], entrypoint = True)
t("ep_read", "printf '${read://pkg:mid}' > @STORE@/seen", entrypoint = True)

t("gen", "cat $SRC_IN > $OUT", [":a"], out = "gen.txt", codegen = "copy")
target(name = "fmt", driver = "hostpaths", deps = {"in": [":a"], "src": [file("src.txt")]},
       run = "cat $SRC_IN > $OUT", out = "src.txt", codegen = "in_place")
t("d", "if [ $(cat $SRC_IN) = ABC ]; then cat @STORE@/a; else printf old; fi > $OUT", [file("src.txt")],
  out = "d.txt", cache = {"remote": "hashout"})
target(name = "upper", driver = "hostpaths", deps = {"in": [":d"], "src": [file("src.txt")]},
       run = "printf $(tr a-z A-Z < $SRC_SRC) > $OUT", out = "src.txt", codegen = "in_place")

t("read_a", "printf '${read://pkg:a}' > $OUT", out = "read_a.txt")
t("read_mid", "printf '${read://pkg:mid}' > $OUT", out = "read_mid.txt")
t("label_a", "printf '${runtime_read://pkg:a}' > $OUT", out = "label_a.txt")
t("label_mid", "printf '${runtime_read://pkg:mid}' > $OUT", out = "label_mid.txt")
t("runner", """v=$(cat $SRC_IN)
echo '{"version": 1, "fingerprint": "'$v'", "runner": "wrap", "config": {"env": {"XR": "'$v'"}}}' > $OUT""",
  [":a"], out = "runner.json")
t("wrapped", "printf $XR > $OUT", out = "wrapped.txt", runner = ":runner")
"#;

/// Machines that share a remote, and what `a` makes on each.
struct Site {
    store: tempfile::TempDir,
    remote: hcore::fsutil::TempDir,
}

impl Site {
    fn new() -> anyhow::Result<Self> {
        Ok(Self {
            store: tempfile::tempdir()?,
            remote: hcore::fsutil::tempdir()?,
        })
    }

    /// An empty machine, on which `a` makes `a`.
    fn machine(&self, a: &str) -> anyhow::Result<Machine> {
        std::fs::write(self.store.path().join("a"), a)?;
        let root = hcore::fsutil::tempdir()?;
        let store = self.store.path().display().to_string();
        write_pkg(root.path(), &BUILD.replace("@STORE@", &store));
        // No host path, so that every target may upload its files.
        let knobs = Knobs::new(vec![]);
        let engine = engine(root.path(), &knobs, Some(self.remote.path()))?;
        Ok(Machine {
            root,
            knobs,
            engine,
        })
    }

    /// An empty machine, on which `a` makes `new`. The remote has `addrs` from
    /// one where it made `old`.
    async fn differing(&self, addrs: &[&str]) -> anyhow::Result<Machine> {
        let warm = self.machine("old")?;
        for addr in addrs {
            assert_eq!(content(&warm, addr).await?, "old", "{addr}");
        }
        self.machine("new")
    }

    /// How many times a credential's producer ran.
    fn fetched(&self) -> usize {
        let log = std::fs::read_to_string(self.store.path().join("fetched"));
        log.map_or(0, |log| log.lines().count())
    }
}

/// The files of `addr`, on a request of its own, one after the other.
async fn content(machine: &Machine, addr: &str) -> anyhow::Result<String> {
    content_with(machine, addr, ResultOptions::default()).await
}

async fn content_with(
    machine: &Machine,
    addr: &str,
    opts: ResultOptions,
) -> anyhow::Result<String> {
    use heph::hartifactcontent::WalkEntryKind;
    use std::io::Read as _;
    let rs = machine.engine.new_state();
    let parsed = parse_addr(addr)?;
    let run =
        Arc::clone(&machine.engine).result_addr(rs.clone(), &parsed, OutputMatcher::All, &opts);
    let result = tokio::time::timeout(std::time::Duration::from_secs(60), run)
        .await
        .with_context(|| format!("{addr} hangs"))?
        .with_context(|| addr.to_owned())?;
    let mut text = String::new();
    for artifact in result.artifacts.iter().chain(&result.support_artifacts) {
        for entry in artifact.walk()? {
            if let WalkEntryKind::File { mut data, .. } = entry?.kind {
                data.read_to_string(&mut text)?;
            }
        }
    }
    drop(result);
    drain(rs).await;
    Ok(text)
}

/// The entries of the credential store of `machine`.
fn stored(machine: &Machine) -> anyhow::Result<usize> {
    let names = std::fs::read_dir(machine.engine.home.join("auth"))?
        .map(|entry| Ok(entry?.path()))
        .collect::<anyhow::Result<Vec<_>>>()?;
    let json = |p: &&std::path::PathBuf| p.extension().is_some_and(|x| x == "json");
    Ok(names.iter().filter(json).count())
}

/// Another process on the same machine.
fn reopened(site: &Site, machine: &Machine) -> anyhow::Result<Machine> {
    let root: &Path = machine.root.path();
    let engine = engine(root, &machine.knobs, Some(site.remote.path()))?;
    Ok(Machine {
        root: hcore::fsutil::tempdir()?,
        knobs: Arc::clone(&machine.knobs),
        engine,
    })
}

/// D6: the material of a credential is made of the real content, and saved
/// under a key that holds no other machine's hashes: the next process, which
/// has the real ones from the start, finds it there. Through the producer's
/// own input, a cached one, and an uncached one.
#[tokio::test(flavor = "multi_thread")]
async fn a_producer_and_its_key_rest_on_the_real_hashes() -> anyhow::Result<()> {
    for (name, cached) in [
        ("direct", "//pkg:a"),
        ("mid", "//pkg:mid"),
        ("uncached", "//pkg:a"),
    ] {
        let site = Site::new()?;
        let cold = site.differing(&[cached]).await?;
        let cred = format!("//pkg:cred_{name}");
        assert_eq!(acquire(&cold.engine, &cred).await?, "new", "{name}");
        assert_eq!(cold.knobs.runs("a"), 1, "{name}");
        let next = reopened(&site, &cold)?;
        assert_eq!(acquire(&next.engine, &cred).await?, "new", "{name}");
        assert_eq!((stored(&cold)?, site.fetched()), (1, 1), "{name}");
    }
    Ok(())
}

/// A credential's tool is the one made of the real content, whether it hands
/// out a file or stages support files alone.
#[tokio::test(flavor = "multi_thread")]
async fn a_credentials_tool_rests_on_the_real_hashes() -> anyhow::Result<()> {
    for (name, cached) in [("out", "//pkg:cli_out"), ("support", "//pkg:support")] {
        let site = Site::new()?;
        let warm = site.machine("old")?;
        assert!(content(&warm, cached).await?.contains("old"), "{name}");
        let cold = site.machine("new")?;
        let cred = format!("//pkg:cred_tool_{name}");
        assert_eq!(acquire(&cold.engine, &cred).await?, "new", "{name}");
        assert_eq!(cold.knobs.runs("a"), 1, "{name}");
    }
    Ok(())
}

/// An entrypoint, which has no key, sees the real content: of a cached dep's
/// file, of one that stages support files alone, and of a value it reads.
#[tokio::test(flavor = "multi_thread")]
async fn an_entrypoint_sees_the_real_content() -> anyhow::Result<()> {
    use heph::engine::{InvokeOutcome, InvokeRequest};
    for (name, cached) in [
        ("ep_out", "//pkg:mid"),
        ("ep_support", "//pkg:support"),
        ("ep_read", "//pkg:mid"),
    ] {
        let site = Site::new()?;
        let cold = site.differing(&[cached]).await?;
        let env = vec![("PATH".into(), "/usr/bin:/bin".into())];
        let addr = parse_addr(&format!("//pkg:{name}"))?;
        let req = InvokeRequest::new(addr, cold.root.path(), env);
        let run = Arc::clone(&cold.engine).invoke(cold.engine.new_state(), req);
        let res = tokio::time::timeout(std::time::Duration::from_secs(60), run).await??;
        let InvokeOutcome::Exited(exit) = res else {
            panic!("{name}: {res:?}")
        };
        assert_eq!(exit, hcore::process::Exit::Code(0), "{name}");
        let seen = std::fs::read_to_string(site.store.path().join("seen"))?;
        assert_eq!(seen, "new", "{name}");
        assert_eq!(cold.knobs.runs("a"), 1, "{name}");
    }
    Ok(())
}

/// A cold hit with a codegen output, asked for no file: what an `in_place` one
/// writes, and the difference a frozen run reports, are made of the real
/// content. Where the published one alone differs from the tree, a frozen run
/// passes.
#[tokio::test(flavor = "multi_thread")]
async fn a_write_back_and_a_frozen_run_rest_on_the_real_hashes() -> anyhow::Result<()> {
    for (case, name, tree, frozen, want) in [
        ("in_place", "fmt", "x", false, Ok("new")),
        ("in_place, same", "fmt", "new", false, Ok("new")),
        ("frozen in_place", "fmt", "x", true, Err("x")),
        ("frozen in_place, same", "fmt", "new", true, Ok("new")),
        ("frozen copy", "gen", "x", true, Err("x")),
        ("frozen copy, same", "gen", "new", true, Ok("new")),
    ] {
        let site = Site::new()?;
        let file = if name == "fmt" { "src.txt" } else { "gen.txt" };
        let addr = format!("//pkg:{name}");
        let warm = site.machine("old")?;
        std::fs::write(warm.root.path().join("pkg").join(file), tree)?;
        assert_eq!(content(&warm, &addr).await?, "old", "{case}");
        let cold = site.machine("new")?;
        std::fs::write(cold.root.path().join("pkg").join(file), tree)?;
        let opts = || ResultOptions {
            frozen,
            ..Default::default()
        };
        let res = request(&cold.engine, &addr, OutputMatcher::None, opts()).await?;
        assert_eq!(res.is_ok(), want.is_ok(), "{case}: {res:?}");
        let (Ok(left) | Err(left)) = want;
        assert_eq!(cold.tree(file)?, left, "{case}");
        let runs = || (cold.knobs.runs("a"), cold.knobs.runs(name));
        assert_eq!(runs(), (1, 1), "{case}");
        // What it made is stored under the keys the next run has.
        let res = request(&cold.engine, &addr, OutputMatcher::None, opts()).await?;
        assert_eq!(res.is_ok(), want.is_ok(), "{case}, again: {res:?}");
        assert_eq!(runs(), (1, 1), "{case}, again");
    }
    Ok(())
}

/// D6: `upper` changes a file that `d`, one of its deps, reads too. What
/// another machine published for `d` over the changed file is what `d` made
/// here over the old one, so the key of the changed tree looks like this run
/// made it. It is not known to: the entry is not filed under it, and there `d`
/// makes something else.
#[tokio::test(flavor = "multi_thread")]
async fn in_place_with_a_published_dep() -> anyhow::Result<()> {
    let site = Site::new()?;
    let warm = site.machine("old")?;
    std::fs::write(warm.root.path().join("pkg/src.txt"), "ABC")?;
    assert_eq!(content(&warm, "//pkg:d").await?, "old");

    let cold = site.machine("new")?;
    let upper = "//pkg:upper";
    // An earlier run saw the changed tree: what was published for it is on
    // this machine, the one place the recomputed key takes it from.
    std::fs::write(cold.root.path().join("pkg/src.txt"), "ABC")?;
    assert_eq!(key(&cold.engine, upper).await?.1, ["//pkg:d"]);
    std::fs::write(cold.root.path().join("pkg/src.txt"), "abc")?;
    resolve(&cold.engine, upper).await?;
    assert_eq!(cold.tree("src.txt")?, "ABC");
    assert_eq!((cold.knobs.runs("d"), cold.knobs.runs("upper")), (1, 1));

    assert_eq!(key(&cold.engine, upper).await?.1, ["//pkg:d"]);
    resolve(&cold.engine, upper).await?;
    assert_eq!((cold.knobs.runs("d"), cold.knobs.runs("upper")), (2, 2));
    Ok(())
}

/// I2: a forced dependent runs over the real content and is uploaded under the
/// key that holds its hashes. Nothing is written under the one it had, whether
/// another machine has files there or not.
#[tokio::test(flavor = "multi_thread")]
async fn a_forced_dependent_uploads_under_the_real_key_alone() -> anyhow::Result<()> {
    for warm in ["//pkg:a", "//pkg:mid"] {
        let site = Site::new()?;
        let cold = site.differing(&[warm]).await?;
        let (unconfirmed, read) = key(&cold.engine, "//pkg:mid").await?;
        assert_eq!(read, ["//pkg:a"], "{warm}");
        let before = objects(site.remote.path())?;
        let force = ResultOptions {
            force: true,
            ..Default::default()
        };
        assert_eq!(content_with(&cold, "//pkg:mid", force).await?, "new");
        assert_eq!((cold.knobs.runs("a"), cold.knobs.runs("mid")), (1, 1));

        let (confirmed, read) = key(&cold.engine, "//pkg:mid").await?;
        assert_eq!(read, Vec::<String>::new(), "{warm}");
        assert_ne!(confirmed, unconfirmed, "{warm}");
        let mut after = objects(site.remote.path())?;
        after.retain(|name, bytes| before.get(name) != Some(bytes));
        let written: Vec<&String> = after.keys().collect();
        assert!(!written.is_empty(), "{warm}: uploaded nothing");
        let under = format!("pkg/mid/{confirmed}/");
        let stray = written.iter().find(|name| !name.starts_with(&under));
        assert_eq!(stray, None, "{warm}: {written:?}");
    }
    Ok(())
}

/// A value read into a target's config, a label no key holds, and the config
/// of a runner are the real content, over a dependent that misses, over a
/// cached target between, and for the files of a hit.
#[tokio::test(flavor = "multi_thread")]
async fn a_difference_reaches_unstaged_inputs() -> anyhow::Result<()> {
    for (name, cached) in [
        ("read_a", "a"),
        ("read_a", "read_a"),
        ("read_mid", "mid"),
        ("read_mid", "read_mid"),
        ("label_a", "a"),
        ("label_mid", "mid"),
        ("wrapped", "a"),
        ("wrapped", "runner"),
        ("wrapped", "wrapped"),
    ] {
        let case = format!("{name} over a cached {cached}");
        let site = Site::new()?;
        let warm = site.machine("old")?;
        content(&warm, &format!("//pkg:{cached}")).await?;
        let cold = site.machine("new")?;
        let made = content(&cold, &format!("//pkg:{name}")).await?;
        assert_eq!(made, "new", "{case}");
        let runs = (cold.knobs.runs("a"), cold.knobs.runs(name));
        assert_eq!(runs, (1, 1), "{case}");
    }
    Ok(())
}
