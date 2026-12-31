#![expect(
    clippy::panic_in_result_fn,
    reason = "restriction/style lints scoped to production code; tests are exempt"
)]
#![expect(
    unused_macros,
    reason = "`common` carries `require_go!`, which this suite does not use: the point is that \
              the runner's environment supplies Go, not the host"
)]

//! `gotool = "host"` **inside a devenv**.
//!
//! `host` means "the `go` this build's environment provides", not "heph's
//! `go`". Without a runner those are the same. With one they can differ. If heph
//! read its own `PATH` there, it would compile with the machine's toolchain
//! under a cache key that claims the environment's. That build is wrong, and
//! nothing fails.
//!
//! So it is not enough that the build succeeds. The test asserts that the
//! compiler version in the binary is the one the runner's environment provides.
//! It asks that environment for the version, so it follows what nixpkgs pins.
//!
//! # Opt-in
//!
//! An environment that nix has never evaluated costs minutes, and this one
//! realises a full Go toolchain. CI runners start empty, so they pay that cost
//! on every push. The test runs only when asked:
//!
//! ```sh
//! HEPH_E2E_DEVENV=1 cargo test -p plugingo-e2e --test devenv_host_toolchain
//! ```

mod common;

use common::make_workspace_host_under_runner;
use std::process::Command;

/// Whatever Go this environment's nixpkgs carries. Not a pinned attribute like
/// `pkgs.go_1_23`: the rolling nixpkgs drops old versions, and the environment
/// then fails to evaluate.
///
/// Any version works, as long as the environment resolves it and not heph. A run
/// can tell a right answer from a wrong one only if this version differs from
/// the host's Go. The test prints a note when they are the same.
const DEVENV_NIX: &str = r#"{ pkgs, ... }: {
  packages = [ pkgs.go ];
}
"#;

const DEVENV_YAML: &str = r#"inputs:
  nixpkgs:
    url: github:cachix/devenv-nixpkgs/rolling
"#;

const GO_MOD: &str = "module example.com/devenvhost\n\ngo 1.21\n";

/// Prints the toolchain that compiled it. `runtime.Version()` is baked in by
/// the compiler, so it reports the `go` that ran, not the `go` on the PATH of
/// whoever runs the binary.
const MAIN_GO: &str = r#"package main

import (
	"fmt"
	"runtime"
)

func main() {
	fmt.Println(runtime.Version())
}
"#;

const BUILD: &str = r#"target(
    name = "runner",
    driver = "devenv.runner",
    mode = "wrap",
    root = "env",
    deps = [glob("env/devenv.*")],
)
"#;

/// `HEPH_E2E_DEVENV` opts in every devenv suite, `crates/e2e`'s included.
/// `HEPH_E2E_DEVENV_GO_SMOKE=1` opts in only this one. CI's `Test` job sets it
/// on the platforms that run this file as a Go smoke test.
fn opted_in() -> bool {
    std::env::var_os("HEPH_E2E_DEVENV").is_some()
        || std::env::var_os("HEPH_E2E_DEVENV_GO_SMOKE").is_some_and(|v| v == "1")
}

macro_rules! skip_unless_opted_in {
    () => {
        if !opted_in() {
            eprintln!(
                "skipping: set HEPH_E2E_DEVENV=1 to run the devenv suite. It evaluates a real \
                 devenv environment and realises a Go toolchain, which costs minutes the first \
                 time any machine sees it."
            );
            return Ok(());
        }
        if which_on_path("devenv").is_none() {
            eprintln!("skipping: HEPH_E2E_DEVENV is set but no `devenv` is on PATH");
            return Ok(());
        }
    };
}

fn which_on_path(name: &str) -> Option<std::path::PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|d| d.join(name))
        .find(|p| p.is_file())
}

/// `go env GOVERSION` as answered **inside** the environment: the version the
/// build must use.
///
/// `root` is the directory that holds `devenv.nix`: the fixture's `env/`
/// subdirectory, not its workspace root. `devenv` resolves its environment from
/// the working directory. In the wrong one it fails in milliseconds, and that
/// looks like a broken environment.
fn devenv_goversion(root: &std::path::Path) -> Option<String> {
    let out = Command::new("devenv")
        .args(["shell", "--", "go", "env", "GOVERSION"])
        .current_dir(root)
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
}

/// `go env GOVERSION` on the host, to say whether this run could tell the two
/// apart at all.
fn host_goversion() -> Option<String> {
    let out = Command::new("go")
        .args(["env", "GOVERSION"])
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn write_fixture(dir: &std::path::Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir.join("env"))?;
    std::fs::write(dir.join("env/devenv.nix"), DEVENV_NIX)?;
    std::fs::write(dir.join("env/devenv.yaml"), DEVENV_YAML)?;
    std::fs::write(dir.join("BUILD"), BUILD)?;
    std::fs::write(dir.join("go.mod"), GO_MOD)?;
    std::fs::create_dir_all(dir.join("cmd"))?;
    std::fs::write(dir.join("cmd/main.go"), MAIN_GO)?;
    Ok(())
}

/// A Go binary built with `gotool = "host"` under a devenv runner is compiled
/// by the **devenv's** Go, not by heph's.
#[tokio::test]
async fn host_toolchain_under_a_devenv_runner_uses_the_devenvs_go() -> anyhow::Result<()> {
    skip_unless_opted_in!();

    let dir = hcore::fsutil::tempdir()?;
    write_fixture(dir.path())?;

    // Not a skip: once the test is opted in, an environment that does not
    // evaluate is a broken fixture, and a skip would report it as a pass.
    let expected = devenv_goversion(&dir.path().join("env")).unwrap_or_else(|| {
        panic!(
            "the fixture environment did not answer `go env GOVERSION`. Run \
             `devenv shell -- go env GOVERSION` in a copy of tests/devenv_host_toolchain.rs's \
             fixture's `env/` to see why."
        )
    });

    // Only a note: if the host has the same Go, the assertion below still holds
    // but cannot tell the two toolchains apart, so the run proves nothing.
    match host_goversion() {
        Some(host) if host == expected => eprintln!(
            "note: the host Go is also {expected}, so this run cannot distinguish the \
             environment's toolchain from heph's"
        ),
        Some(host) => eprintln!("host Go is {host}; the environment provides {expected}"),
        None => eprintln!("note: no host `go`, so a wrong resolution would have failed outright"),
    }

    // `make_workspace_*` takes ownership of the fixture tempdir, so the staged
    // binary needs somewhere of its own that lives to the end of the test.
    let dir_keep = tempfile::tempdir()?;
    let ws = make_workspace_host_under_runner(dir, "//:runner")?;
    let result = ws.run("//cmd:build@v=host").await?;

    // `artifact_paths` yields entry paths *inside* the artifact, not files on
    // disk, so stage the bytes and run those.
    let bytes = common::artifact_bytes(&result);
    assert!(!bytes.is_empty(), "the build must produce a binary");
    let staged = dir_keep.path().join("built-bin");
    std::fs::write(&staged, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755))?;
    }

    let out = Command::new(&staged)
        .output()
        .unwrap_or_else(|e| panic!("run the built binary {staged:?}: {e}"));
    assert!(out.status.success(), "the built binary must run: {out:?}");
    let reported = String::from_utf8_lossy(&out.stdout).trim().to_string();

    assert_eq!(
        reported, expected,
        "the binary must be compiled by the Go the runner's environment provides. Reported \
         {reported}, environment has {expected} — a mismatch means `gotool = \"host\"` resolved \
         `go` from heph's PATH and then ran that host binary inside the environment."
    );
    Ok(())
}
