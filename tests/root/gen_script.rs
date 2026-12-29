//! `gen` regenerates the checkout it is run from.
//!
//! A devenv shell's `$DEVENV_ROOT` is wherever the shell was started. An
//! agent in a second worktree runs `gen` from a shell started in the main
//! checkout, so a `gen` anchored at `$DEVENV_ROOT` deleted and regenerated the
//! main checkout's `gen/`, under whatever was building there, and left the
//! worktree without one. `gen` now works on the cargo workspace around the
//! current directory, as `target-dir .` does, and refuses one that is not a
//! heph checkout rather than `rm -rf` its `gen/`.
//!
//! The scripts' own text from `devenv.nix` runs under `bash`, with `buf` and
//! `cargo run` stubbed: what is checked is where they write, and when, not what
//! they generate. `tools/protogen/tests/generated.rs` runs the real generator.

use crate::target_dir_script::{devenv, scripts};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

/// `name`'s body from `devenv.nix`, as the shell sees it.
fn script(name: &str) -> String {
    let body = scripts(&devenv())
        .into_iter()
        .find(|(n, _)| n == name)
        .map(|(_, body)| body)
        .unwrap_or_else(|| panic!("devenv.nix defines {name}"));
    // Nix unescapes `''${` to `${` before the shell sees it.
    body.replace("''${", "${")
}

fn write_exe(path: &Path, body: &str) {
    std::fs::write(path, format!("#!/usr/bin/env bash\n{body}")).expect("write script");
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
}

/// An empty cargo workspace in `dir`, a heph checkout when `heph` is set
/// (its `buf.gen.yaml` and `proto/Cargo.toml.tpl`), with a stale `gen/`.
fn workspace(dir: &Path, heph: bool) -> PathBuf {
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = []\n")
        .expect("write Cargo.toml");
    if heph {
        std::fs::write(dir.join("buf.gen.yaml"), "version: v2\n").expect("write buf.gen.yaml");
        std::fs::create_dir_all(dir.join("proto")).expect("mkdir proto");
        std::fs::write(dir.join("proto/Cargo.toml.tpl"), "[package]\n").expect("write tpl");
    }
    std::fs::create_dir_all(dir.join("gen")).expect("mkdir gen");
    std::fs::write(dir.join("gen/stale"), "").expect("write stale");
    std::fs::create_dir_all(dir.join("sub")).expect("mkdir sub");
    dir.canonicalize().expect("canonicalize")
}

/// Where the stub of `cargo run` writes the directory it ran in and its
/// arguments, below the workspace.
const PROTOGEN: &str = "protogen-ran";

/// Run `gen` from `cwd`, in a shell started in `root`. `gen-proto` is its own
/// `devenv.nix` text; `buf` records the directory it was run in, below the one
/// it is told to write to. `env` overrides what the stubs and `gen` read:
/// `FAIL=buf` or `FAIL=cargo` makes that one fail.
fn run_gen_with(root: &Path, cwd: &Path, env: &[(&str, &str)]) -> Output {
    let bin = tempfile::tempdir().expect("bin tempdir");
    write_exe(&bin.path().join("gen-proto"), &script("gen-proto"));
    write_exe(
        &bin.path().join("buf"),
        r#"[ "$FAIL" != buf ] || exit 1
[ "$1 $2" = "generate -o" ] || { echo "buf $*" >&2; exit 1; }
mkdir -p "$3/gen/proto/src" && printf %s "$PWD" > "$3/gen/proto/src/where""#,
    );
    // The real one says where the workspace is. It can't read one whose
    // `gen/proto` is missing, so `cargo run` before that would fail.
    let real = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    write_exe(
        &bin.path().join("cargo"),
        &format!(
            r#"[ "$1" = run ] || exec {real} "$@"
[ "$FAIL" != cargo ] || exit 1
[ -f gen/proto/Cargo.toml ] || {{ echo "no gen/proto yet" >&2; exit 1; }}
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
        .arg(script("gen"))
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
fn gen_regenerates_the_checkout_it_is_run_from_not_the_shells() {
    let a = tempfile::tempdir().expect("tempdir");
    let b = tempfile::tempdir().expect("tempdir");
    let root = workspace(a.path(), true);
    let worktree = workspace(b.path(), true);

    // From a subdirectory, as an agent in a crate of its worktree would.
    let out = run_gen(&root, &worktree.join("sub"));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "gen failed: {stderr}");

    assert!(
        root.join("gen/stale").exists() && !root.join(PROTOGEN).exists(),
        "the shell's checkout was left alone"
    );
    assert!(
        !worktree.join("gen/stale").exists(),
        "the worktree's gen/ was replaced"
    );
    assert_eq!(
        std::fs::read_to_string(worktree.join("gen/proto/src/where")).expect("buf ran"),
        worktree.display().to_string(),
        "buf read the worktree's root"
    );
    assert!(
        worktree.join("gen/proto/Cargo.toml").exists(),
        "the crate manifest was copied in"
    );
    assert_eq!(
        std::fs::read_to_string(worktree.join(PROTOGEN)).expect("protogen ran"),
        format!("{}: run -p protogen -- generate", worktree.display()),
        "the plugin protocol was generated at the worktree's root"
    );
    assert!(
        stderr.contains(&worktree.join("gen").display().to_string()),
        "gen says which gen/ it regenerated: {stderr}"
    );
}

/// As in a fresh clone.
#[test]
fn gen_needs_nothing_generated_before() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = workspace(dir.path(), true);
    std::fs::remove_dir_all(root.join("gen")).expect("remove gen/");
    let out = run_gen(&root, &root);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "gen failed: {stderr}");
    assert!(root.join("gen/proto/src/where").exists() && root.join(PROTOGEN).exists());
}

/// Every session begins with `gen`, and cargo builds what has a new time: here,
/// nearly the whole workspace.
#[test]
fn gen_leaves_the_times_of_what_it_would_write_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = workspace(dir.path(), true);
    assert!(run_gen(&root, &root).status.success());
    let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
    let files = ["gen/proto/src/where", "gen/proto/Cargo.toml"].map(|f| root.join(f));
    let time = |file: &PathBuf| {
        let meta = std::fs::metadata(file).expect("a generated file");
        meta.modified().expect("its time")
    };
    for file in &files {
        let file = std::fs::File::options().write(true).open(file);
        file.expect("open").set_modified(old).expect("set its time");
    }
    std::fs::remove_file(root.join(PROTOGEN)).expect("protogen ran");

    assert!(run_gen(&root, &root).status.success());
    assert!(files.iter().all(|file| time(file) == old));
    assert!(root.join(PROTOGEN).exists(), "protogen decides for itself");

    std::fs::write(root.join("proto/Cargo.toml.tpl"), "[package]\n#\n").expect("write tpl");
    assert!(run_gen(&root, &root).status.success());
    assert!(time(&files[1]) > old, "a change is written");
}

#[test]
fn gen_fails_with_either_generator() {
    let dir = tempfile::tempdir().expect("tempdir");
    let root = workspace(dir.path(), true);
    let out = run_gen_with(&root, &root, &[("FAIL", "buf")]);
    assert!(!out.status.success(), "buf failed");
    assert!(
        root.join("gen/stale").exists() && !root.join(PROTOGEN).exists(),
        "a schema that buf refuses takes no gen/ away"
    );
    let out = run_gen_with(&root, &root, &[("FAIL", "cargo")]);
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

    // Another cargo project: its own `gen/` is not heph's to delete.
    let out = run_gen(&root, &other);
    assert!(!out.status.success(), "gen ran in a non-heph workspace");
    assert!(
        other.join("gen/stale").exists() && !other.join(PROTOGEN).exists(),
        "its gen/ was kept"
    );

    // No cargo workspace at all: an error, not a fallback to the shell's.
    let out = run_gen(&root, &c.path().canonicalize().expect("canonicalize"));
    assert!(!out.status.success(), "gen ran outside any workspace");

    assert!(
        root.join("gen/stale").exists(),
        "the shell's checkout was left alone"
    );
}
