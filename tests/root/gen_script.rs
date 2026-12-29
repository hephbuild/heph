//! `gen` writes in the checkout it is run from.
//!
//! A devenv shell's `$DEVENV_ROOT` is wherever the shell was started. An
//! agent in a second worktree runs `gen` from a shell started in the main
//! checkout, so a `gen` anchored at `$DEVENV_ROOT` would write the main
//! checkout's generated code, under whatever was building there, and leave the
//! worktree without any. `gen` works on the cargo workspace around the current
//! directory, as `target-dir .` does, and refuses one that is not a heph
//! checkout.
//!
//! The script's own text from `devenv.nix` runs under `bash`, with `cargo run`
//! stubbed: what is checked is where it runs the generator, not what that one
//! writes. `tools/protogen/tests/generated.rs` runs the real one.

use crate::target_dir_script::{devenv, scripts};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// `gen`'s body from `devenv.nix`, as the shell sees it.
fn script() -> String {
    let body = scripts(&devenv())
        .into_iter()
        .find(|(n, _)| n == "gen")
        .map(|(_, body)| body)
        .expect("devenv.nix defines gen");
    // Nix unescapes `''${` to `${` before the shell sees it.
    body.replace("''${", "${")
}

fn write_exe(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/usr/bin/env bash\n{body}")).expect("write script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// An empty cargo workspace in `dir`, a heph checkout when `heph` is set
/// (its `proto/protocol`).
fn workspace(dir: &Path, heph: bool) -> PathBuf {
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = []\n")
        .expect("write Cargo.toml");
    if heph {
        std::fs::create_dir_all(dir.join("proto/protocol")).expect("mkdir proto/protocol");
    }
    std::fs::create_dir_all(dir.join("sub")).expect("mkdir sub");
    dir.canonicalize().expect("canonicalize")
}

/// Where the stub of `cargo run` writes the directory it ran in and its
/// arguments, below the workspace.
const PROTOGEN: &str = "protogen-ran";

/// Run `gen` from `cwd`, in a shell started in `root`. `env` overrides what the
/// stub and `gen` read: `FAIL=1` makes the generator fail.
fn run_gen_with(root: &Path, cwd: &Path, env: &[(&str, &str)]) -> Output {
    let bin = tempfile::tempdir().expect("bin tempdir");
    // The real one says where the workspace is.
    let real = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    write_exe(
        &bin.path().join("cargo"),
        &format!(
            r#"[ "$1" = run ] || exec {real} "$@"
[ -z "$FAIL" ] || exit 1
printf %s "$PWD: $*" > {PROTOGEN}"#
        ),
    );
    let path = format!(
        "{}:{}",
        bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    Command::new("bash")
        .arg("-c")
        .arg(script())
        .current_dir(cwd)
        .env("DEVENV_ROOT", root)
        .env("PATH", path)
        .env_remove("CI")
        .env("FAIL", "")
        .envs(env.iter().copied())
        .output()
        .expect("run bash")
}

fn run_gen(root: &Path, cwd: &Path) -> Output {
    run_gen_with(root, cwd, &[])
}

#[test]
fn gen_writes_in_the_checkout_it_is_run_from_not_the_shells() {
    let a = tempfile::tempdir().expect("tempdir");
    let b = tempfile::tempdir().expect("tempdir");
    let root = workspace(a.path(), true);
    let worktree = workspace(b.path(), true);

    // From a subdirectory, as an agent in a crate of its worktree would.
    let out = run_gen(&root, &worktree.join("sub"));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "gen failed: {stderr}");

    assert!(
        !root.join(PROTOGEN).exists(),
        "the shell's checkout was left alone"
    );
    assert_eq!(
        std::fs::read_to_string(worktree.join(PROTOGEN)).expect("protogen ran"),
        format!("{}: run -p protogen -- generate", worktree.display()),
        "the plugin protocol was generated at the worktree's root"
    );
}

#[test]
fn gen_fails_with_its_generator() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = workspace(dir.path(), true);
    let out = run_gen_with(&root, &root, &[("FAIL", "1")]);
    assert!(!out.status.success(), "protogen failed");
}

/// CI's `Codegen` job hands its tree to every other one. A stale `Cargo.lock`
/// that cargo mended there would pass each `--locked` after it.
#[test]
fn gen_mends_no_lockfile_in_ci() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = workspace(dir.path(), true);
    assert!(
        run_gen_with(&root, &root, &[("CI", "true")])
            .status
            .success()
    );
    let ran = std::fs::read_to_string(root.join(PROTOGEN)).expect("protogen ran");
    assert!(
        ran.ends_with(": run --locked -p protogen -- generate"),
        "{ran}"
    );
}

#[test]
fn gen_refuses_a_directory_that_is_not_a_heph_checkout() {
    let a = tempfile::tempdir().expect("tempdir");
    let b = tempfile::tempdir().expect("tempdir");
    let c = tempfile::tempdir().expect("tempdir");
    let root = workspace(a.path(), true);
    let other = workspace(b.path(), false);

    let out = run_gen(&root, &other);
    assert!(!out.status.success(), "gen ran in a non-heph workspace");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("not a heph checkout"), "{stderr}");
    assert!(!other.join(PROTOGEN).exists());

    // No cargo workspace at all: an error, not a fallback to the shell's.
    let out = run_gen(&root, &c.path().canonicalize().expect("canonicalize"));
    assert!(!out.status.success(), "gen ran outside any workspace");

    assert!(
        !root.join(PROTOGEN).exists(),
        "the shell's checkout was left alone"
    );
}
