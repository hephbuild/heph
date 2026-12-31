#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]

//! The `devenv.runner` driver against a **real** `devenv`.
//!
//! The unit tests cover the parts: the `env -0` parse, the mode parse, and what
//! moves the fingerprint and what does not. They cannot prove these three
//! things:
//!
//! - `devenv shell -- env -0` produces what the driver assumes.
//! - The captured environment reaches a target.
//! - The fingerprint is the same across two independent evaluations of the same
//!   environment. If it is not, every consumer in the workspace misses the cache
//!   on every build, and no error points to the cause.
//!
//! # Opt-in, not auto-skip
//!
//! Unlike the docker suite, this one does not run just because the tool is
//! present. A devenv environment that nix has never evaluated costs **~2m40s**.
//! The second time it costs ~4s, because nix's eval cache is keyed on content.
//! CI runners are ephemeral, so CI would pay the first number on every push, on
//! three platforms.
//!
//! So these tests run only with `HEPH_E2E_DEVENV=1`, and print a message when
//! they skip. Run them when you change the devenv driver:
//!
//! ```sh
//! HEPH_E2E_DEVENV=1 cargo test -p e2e --test e2e devenv_runner::
//! ```
//!
//! CI never sets `HEPH_E2E_DEVENV`, so these tests only run locally, by hand.
//! CI's Go smoke test opts in with `HEPH_E2E_DEVENV_GO_SMOKE`, which only
//! `plugingo-e2e` reads.

use crate::common;

use heph::engine::driver_managed::{ManagedDriver, ManagedRunRequest, ManagedRunResponse};
use hplugin_devenv::plugindevenv;
use htestkit::WorkspaceBuilder;

/// The environment every fixture evaluates.
///
/// All tests use the same one on purpose. nix caches an evaluation by content,
/// so a shared environment costs one evaluation, not one per test. `env.*` is
/// the cheapest thing devenv can contribute: without packages, there are no
/// store paths to realise.
const DEVENV_NIX: &str = r#"{ pkgs, ... }: {
  env.XR_DEVENV_MARKER = "hello-from-devenv";
}
"#;

const DEVENV_YAML: &str = r#"inputs:
  nixpkgs:
    url: github:cachix/devenv-nixpkgs/rolling
"#;

/// Skips the test unless the user opted in. The module header says why this does
/// not check for the tool instead.
macro_rules! skip_unless_opted_in {
    () => {
        if std::env::var_os("HEPH_E2E_DEVENV").is_none() {
            eprintln!(
                "skipping: set HEPH_E2E_DEVENV=1 to run the devenv suite. It evaluates a real \
                 devenv environment, which costs ~2m40s the first time any machine sees it."
            );
            return Ok(());
        }
        if which_devenv().is_none() {
            eprintln!("skipping: HEPH_E2E_DEVENV is set but no `devenv` is on PATH");
            return Ok(());
        }
    };
}

fn which_devenv() -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join("devenv"))
        .find(|p| p.is_file())
}

fn workspace() -> htestkit::Workspace {
    workspace_recording(None)
}

/// [`workspace`]. When `declared` is given, it records the `host_paths` that
/// every run of the runner driver returns.
fn workspace_recording(declared: Option<Declared>) -> htestkit::Workspace {
    WorkspaceBuilder::new()
        .expect("workspace tempdir")
        .with_provider(|init| {
            Box::new(heph::pluginbuildfile::Provider::new(
                init.root.to_path_buf(),
                init.runtime.clone(),
                std::sync::Arc::clone(&init.functions),
            ))
        })
        .with_managed_driver(Box::new(
            heph::pluginexec::Driver::new_bash().with_host_path(),
        ))
        .with_plugin("devenv", move |init| {
            let driver = plugindevenv::Driver::new(&init.home.join("devenv-runner"));
            let parts = heph::engine::PluginParts::default();
            Ok(match declared {
                Some(declared) => parts.with_managed_driver(Box::new(RecordsHostPaths {
                    inner: driver,
                    declared,
                })),
                None => parts.with_managed_driver(Box::new(driver)),
            })
        })
        .build()
        .expect("build workspace")
}

/// The host paths that the runs declared, in run order.
type Declared = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

/// The runner driver, which also records the `host_paths` each run returns. The
/// engine checks those paths on every later hit.
struct RecordsHostPaths {
    inner: plugindevenv::Driver,
    declared: Declared,
}

#[async_trait::async_trait]
impl ManagedDriver for RecordsHostPaths {
    fn config(
        &self,
        req: hplugin::driver::ConfigRequest,
    ) -> anyhow::Result<hplugin::driver::ConfigResponse> {
        ManagedDriver::config(&self.inner, req)
    }
    fn schema(&self) -> hplugin::driver::DriverSchema {
        ManagedDriver::schema(&self.inner)
    }
    async fn parse(
        &self,
        req: hplugin::driver::ParseRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ParseResponse> {
        ManagedDriver::parse(&self.inner, req, ctoken).await
    }
    async fn apply_transitive(
        &self,
        req: hplugin::driver::ApplyTransitiveRequest,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<hplugin::driver::ApplyTransitiveResponse> {
        ManagedDriver::apply_transitive(&self.inner, req, ctoken).await
    }
    async fn run<'a, 'io>(
        &self,
        req: ManagedRunRequest<'a, 'io>,
        ctoken: &(dyn hcore::hasync::Cancellable + Send + Sync),
    ) -> anyhow::Result<ManagedRunResponse> {
        let res = ManagedDriver::run(&self.inner, req, ctoken).await?;
        self.declared
            .lock()
            .expect("declared lock")
            .extend(res.host_paths.iter().map(|p| p.as_str().to_owned()));
        Ok(res)
    }
}

/// The `/nix/store/<hash>-` prefix of every store path that `text` names. The
/// hash part must be nix32, as nix writes it. nix32 has no `e`, `o`, `t` or `u`,
/// so the `/nix/store/eeee…` output placeholders of a dev environment are
/// skipped.
///
/// The prefix stops at the hash because the path can be followed by a byte that
/// nix allows in a name, as in `<path>=<flag value>`. The whole path would then
/// not match.
fn store_hash_prefixes(text: &str) -> std::collections::BTreeSet<&str> {
    const STORE: &str = "/nix/store/";
    const NIX32: &[u8] = b"0123456789abcdfghijklmnpqrsvwxyz";
    text.match_indices(STORE)
        .filter_map(|(start, _)| {
            let end = start + STORE.len() + 33;
            let prefix = text.get(start..end)?;
            let hash = prefix.get(STORE.len()..end - start - 1)?;
            (hash.bytes().all(|b| NIX32.contains(&b)) && prefix.ends_with('-')).then_some(prefix)
        })
        .collect()
}

/// Writes the devenv files and a `devenv.runner` target over them.
fn write_env(ws: &htestkit::Workspace, mode: &str, extra: &str) {
    ws.write_file("env/devenv.nix", DEVENV_NIX);
    ws.write_file("env/devenv.yaml", DEVENV_YAML);
    ws.write_build_file(
        "env",
        &format!(
            r#"
target(
    name = "runner",
    driver = "devenv.runner",
    mode = "{mode}",
    deps = [glob("devenv.*")],
)
{extra}
"#
        ),
    );
}

/// In wrap mode, the environment that devenv describes reaches the target.
///
/// Only `devenv.nix` sets the marker, so a target that sees it got it through
/// the capture.
#[tokio::test]
async fn wrap_mode_puts_the_devenv_environment_in_the_target() -> anyhow::Result<()> {
    skip_unless_opted_in!();
    let ws = workspace();
    write_env(
        &ws,
        "wrap",
        r#"
target(
    name = "consumer",
    driver = "bash",
    run = "echo \"marker=$XR_DEVENV_MARKER\" > $OUT",
    out = "result.txt",
    runner = "//env:runner",
)
"#,
    );

    let got = common::artifact_string(&*ws.run("//env:consumer").await?);
    assert!(
        got.contains("marker=hello-from-devenv"),
        "the devenv environment must reach the target; got {got:?}"
    );
    Ok(())
}

/// Two independent evaluations of the same environment must produce
/// byte-identical output. This is the most important test here.
///
/// If one ambient value (a temp path, a pid, a timestamp) gets into the capture,
/// the runner's hashout moves on every build. Every consumer in the workspace
/// then misses the cache on every build, and no error says why.
///
/// The test uses two workspaces so that the tree paths differ too. In a single
/// directory, a capture that holds its own sandbox path would pass.
#[tokio::test]
async fn the_runner_output_is_identical_across_two_workspaces() -> anyhow::Result<()> {
    skip_unless_opted_in!();

    let mut outputs = Vec::new();
    for _ in 0..2 {
        let ws = workspace();
        write_env(&ws, "wrap", "");
        outputs.push(common::artifact_string(&*ws.run("//env:runner").await?));
    }

    let (first, second) = (&outputs[0], &outputs[1]);
    assert_eq!(
        first, second,
        "two evaluations of one environment must produce identical bytes — otherwise the \
         runner's hashout moves every build and every consumer full-misses forever"
    );
    assert!(
        first.contains("\"fingerprint\""),
        "the runner must declare a fingerprint; got {first}"
    );
    assert!(
        first.contains("hello-from-devenv"),
        "wrap mode must carry the captured environment; got {first}"
    );
    Ok(())
}

/// Session mode emits a `session` config whose launch enters devenv, and a
/// fingerprint derived in the same way as in wrap mode. Session mode needs the
/// evaluation only for the fingerprint, which must describe the environment
/// itself and not the files that declare it.
#[tokio::test]
async fn session_mode_emits_a_launch_and_the_same_fingerprint() -> anyhow::Result<()> {
    skip_unless_opted_in!();

    let wrap_ws = workspace();
    write_env(&wrap_ws, "wrap", "");
    let wrap = common::artifact_string(&*wrap_ws.run("//env:runner").await?);

    let session_ws = workspace();
    write_env(&session_ws, "session", "");
    let session = common::artifact_string(&*session_ws.run("//env:runner").await?);

    assert!(session.contains("\"runner\": \"session\""), "got {session}");
    assert!(session.contains("\"launch\""), "got {session}");
    assert!(
        session.contains("shell"),
        "the launch must enter the devenv shell; got {session}"
    );

    // Both modes derive the fingerprint from the resolved environment, so the
    // same environment has the same fingerprint in both. The *configs* differ,
    // so the hashouts still differ. That is correct: a target's output can
    // depend on its parent processes, so the two modes must not share cache
    // entries.
    let fp = |doc: &str| {
        doc.lines()
            .find(|l| l.contains("\"fingerprint\""))
            .map(str::trim)
            .map(str::to_string)
            .expect("a fingerprint line")
    };
    assert_eq!(fp(&wrap), fp(&session));
    assert_ne!(
        wrap, session,
        "the two modes must not emit identical bytes, or they would share a cache entry"
    );
    Ok(())
}

/// With the real `nix`, the run declares one host path. The path exists, the
/// gcroot under heph's home links it, and its closure holds every store path
/// that `runner.json` names. So a `nix-collect-garbage` cannot remove anything
/// that a cached `runner.json` gives its consumers.
///
/// The unit tests prove the same with a fake `nix`. Only this test proves that
/// `builtins.toFile` over `builtins.storePath` references what it was given.
#[tokio::test]
async fn the_declared_root_is_rooted_and_its_closure_covers_runner_json() -> anyhow::Result<()> {
    skip_unless_opted_in!();

    let declared = Declared::default();
    let ws = workspace_recording(Some(std::sync::Arc::clone(&declared)));
    write_env(&ws, "wrap", "");
    let doc = common::artifact_string(&*ws.run("//env:runner").await?);

    let declared = declared.lock().expect("declared lock").clone();
    let [root] = declared.as_slice() else {
        panic!("one run declares exactly one host path; got {declared:?}")
    };
    assert!(
        std::path::Path::new(root).exists(),
        "the declared path {root} exists"
    );
    let gcroot = ws
        .engine
        .home
        .as_path()
        .join("devenv-runner/gcroots")
        .join(heph::htaddr::parse_addr("//env:runner")?.hash_str());
    assert_eq!(
        std::fs::read_link(&gcroot)?,
        std::path::Path::new(root),
        "the gcroot {gcroot:?} links the declared path"
    );

    let out = std::process::Command::new("nix-store")
        .args(["--query", "--requisites", root])
        .output()?;
    assert!(
        out.status.success(),
        "nix-store --query --requisites {root}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let requisites = String::from_utf8(out.stdout)?;
    let closure = store_hash_prefixes(&requisites);
    let named = store_hash_prefixes(&doc);
    assert!(!named.is_empty(), "runner.json names store paths: {doc}");
    let outside: Vec<_> = named.difference(&closure).collect();
    assert!(
        outside.is_empty(),
        "store paths runner.json names but the root's closure lacks: {outside:?}"
    );
    Ok(())
}
