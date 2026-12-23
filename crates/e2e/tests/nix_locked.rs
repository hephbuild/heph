//! The builtin `nix` driver over the real engine, its registration and BUILD
//! files (spec "published output hashes", I6 and I7): a target whose
//! `nixpkgs` is locked to a commit does not run nix on a machine whose
//! dependents are on the remote cache; one on a branch does.
//!
//! nix is a shell script that logs its calls, so nothing here needs nix.
//!
//! A separate binary, not a module of `tests/e2e`: `//@heph/bin:nix` finds nix
//! on this process's `PATH`, which each [`Machine`] sets.

#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

mod common;

use common::{artifact_string, buildfile_provider, drain};
use heph::commands::bootstrap;
use heph::engine::{Config, EResult, Engine, OutputMatcher, RemoteCacheDef, ResultOptions};
use heph::htaddr::parse_addr;
use heph::pluginexec;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Held by every test: each sets `PATH`.
static PATH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";

/// `top` runs a program of the nix target `env`; `other` does too, and only
/// the cold machine asks for it.
const BUILD: &str = r#"
target(name = "env", driver = "nix", nixpkgs = "github:NixOS/nixpkgs/@REF@",
       packages = ["pkgs.greet"], programs = ["greet"])
target(name = "top", driver = "bash", tools = ["//pkg:env"], run = "greet > $OUT", out = "t.txt")
target(name = "other", driver = "bash", tools = ["//pkg:env"], run = "greet > $OUT", out = "o.txt")
"#;

/// A workspace with an empty home, and a nix of its own at its own path.
struct Machine {
    root: hcore::fsutil::TempDir,
    engine: Arc<Engine>,
}

impl Machine {
    /// Makes this process's `PATH` the machine's: the caller holds
    /// [`PATH_LOCK`].
    fn new(nixpkgs_ref: &str, remote: &Path, has_nix: bool) -> anyhow::Result<Self> {
        let root = hcore::fsutil::tempdir()?;
        std::fs::create_dir_all(root.path().join("pkg"))?;
        std::fs::write(
            root.path().join("pkg/BUILD"),
            BUILD.replace("@REF@", nixpkgs_ref),
        )?;
        let mut path = "/usr/bin:/bin".to_owned();
        if has_nix {
            let bin = write_nix(root.path())?;
            path = format!("{}:{path}", bin.display());
        }
        // SAFETY: nextest runs each test in a process of its own, and under
        // `cargo test` every test of this binary holds `PATH_LOCK`.
        unsafe { std::env::set_var("PATH", path) };

        let mut e = Engine::new(Config {
            remote_caches: vec![RemoteCacheDef {
                name: "shared".to_owned(),
                uri: format!("file://{}", remote.display()),
                read: true,
                write: true,
                concurrency: 10,
                endpoint: None,
                region: None,
                credential: None,
            }],
            ..Config::for_tests(root.path())
        })?;
        e.register_provider(|init| buildfile_provider(init.root.to_path_buf(), init))?;
        e.register_managed_driver(|_| Box::new(pluginexec::Driver::new_bash().with_host_path()))?;
        bootstrap::register_builtin_plugins(&mut e, &root.path().join("home"))?;
        Ok(Self {
            root,
            engine: Arc::new(e),
        })
    }

    /// The subcommands nix was run with, in order.
    fn nix_runs(&self) -> Vec<String> {
        std::fs::read_to_string(self.root.path().join("nix-calls"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    async fn result(&self, addr: &str, outputs: OutputMatcher) -> anyhow::Result<Arc<EResult>> {
        let rs = self.engine.new_state();
        let res = Arc::clone(&self.engine)
            .result_addr(
                rs.clone(),
                &parse_addr(addr)?,
                outputs,
                &ResultOptions::default(),
            )
            .await;
        drain(rs).await;
        res
    }

    /// Resolves `addr` as `heph run` does: no files asked for.
    async fn resolve(&self, addr: &str) -> anyhow::Result<()> {
        self.result(addr, OutputMatcher::None).await.map(drop)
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

/// Writes a `nix` that logs each call to `<root>/nix-calls` and answers with
/// an env under `<root>/store`; returns the directory it is in.
fn write_nix(root: &Path) -> anyhow::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let write = |path: &Path, script: String| -> anyhow::Result<()> {
        std::fs::write(path, script)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    };
    let bin = root.join("nix-bin");
    let store = root.join("store/bin");
    std::fs::create_dir_all(&bin)?;
    std::fs::create_dir_all(&store)?;
    write(&store.join("greet"), "#!/bin/sh\necho hello\n".to_owned())?;
    let root = root.display();
    write(
        &bin.join("nix"),
        format!(
            "#!/bin/sh\n\
             case \"$*\" in\n\
             *'flake metadata'*) echo metadata >> '{root}/nix-calls'\n\
               echo '{{\"url\":\"github:NixOS/nixpkgs/{COMMIT}\"}}' ;;\n\
             *) echo build >> '{root}/nix-calls'; echo '{root}/store' ;;\n\
             esac\n"
        ),
    )?;
    Ok(bin)
}

/// A remote holding what a machine that ran nix built of `//pkg:top`, and the
/// `hashin`s of `env` and `top` there.
async fn warm(nixpkgs_ref: &str) -> anyhow::Result<(hcore::fsutil::TempDir, [String; 2])> {
    let remote = hcore::fsutil::tempdir()?;
    let machine = Machine::new(nixpkgs_ref, remote.path(), true)?;
    machine.resolve("//pkg:top").await?;
    assert_eq!(machine.nix_runs(), ["metadata", "build"]);
    let hashins = [
        machine.hashin("//pkg:env").await?,
        machine.hashin("//pkg:top").await?,
    ];
    Ok((remote, hashins))
}

/// I6: with nix at another path, or with none, a cold machine computes the
/// same keys and takes the dependent from the remote without running nix.
#[tokio::test(flavor = "multi_thread")]
async fn the_nix_path_never_reaches_a_locked_key() -> anyhow::Result<()> {
    let _path = PATH_LOCK.lock().await;
    let (remote, [env, top]) = warm(COMMIT).await?;
    for has_nix in [true, false] {
        let cold = Machine::new(COMMIT, remote.path(), has_nix)?;
        assert_eq!(cold.hashin("//pkg:env").await?, env, "nix: {has_nix}");
        assert_eq!(cold.hashin("//pkg:top").await?, top, "nix: {has_nix}");
        // Without nix a miss could not succeed: it has to run `env`.
        cold.resolve("//pkg:top").await?;
        assert!(cold.nix_runs().is_empty(), "{:?}", cold.nix_runs());
    }
    Ok(())
}

/// What the remote does not hold still runs nix first, and works.
#[tokio::test(flavor = "multi_thread")]
async fn a_miss_over_a_locked_ref_runs_nix() -> anyhow::Result<()> {
    let _path = PATH_LOCK.lock().await;
    let (remote, _) = warm(COMMIT).await?;
    let cold = Machine::new(COMMIT, remote.path(), true)?;
    let res = cold.result("//pkg:other", OutputMatcher::All).await?;
    assert_eq!(artifact_string(&res), "hello\n");
    assert_eq!(cold.nix_runs(), ["metadata", "build"]);
    Ok(())
}

/// I7: a branch can name other packages on every machine, so nix runs before
/// the dependent has a key at all.
#[tokio::test(flavor = "multi_thread")]
async fn an_unlocked_ref_runs_nix_on_every_machine() -> anyhow::Result<()> {
    let _path = PATH_LOCK.lock().await;
    let (remote, _) = warm("nixos-unstable").await?;
    let cold = Machine::new("nixos-unstable", remote.path(), true)?;
    cold.resolve("//pkg:top").await?;
    assert_eq!(cold.nix_runs(), ["metadata", "build"]);
    Ok(())
}
