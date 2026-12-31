//! A devenv script that builds must read its artifacts from the workspace it
//! built.
//!
//! `target-dir` answers for `$DEVENV_ROOT`, the checkout where the shell was
//! started, because scripts such as `run-release` run against *other* projects.
//! But `cargo build` builds the workspace it is run from, and in a second
//! worktree that is a different checkout. There, an `e2e` that asks for the bare
//! `target-dir` builds the worktree, then stages and tests the main checkout's
//! stale binaries, and passes. So a script that builds asks `target-dir .`.
//!
//! The test stays cheap: one file read, string work, and two `cargo
//! locate-project` calls against empty manifests.

use std::path::{Path, PathBuf};
use std::process::Command;

pub(crate) fn devenv() -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("devenv.nix");
    std::fs::read_to_string(&path).expect("read devenv.nix")
}

/// Every `scripts.<name>.exec = ''…'';` body in `devenv.nix`, by name.
pub(crate) fn scripts(devenv: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = devenv;
    while let Some((_, after)) = rest.split_once("scripts.") {
        rest = after;
        let Some((name, after)) = after.split_once(".exec = ''") else {
            continue;
        };
        // A name is one identifier. Anything else is prose that mentions
        // `scripts.` before a later definition.
        if name.contains(|c: char| c.is_whitespace() || c == '=') {
            continue;
        }
        let (body, _) = after.split_once("'';").expect("script body is closed");
        out.push((name.to_string(), body.to_string()));
    }
    out
}

/// The body of `installPlugin`, which generates every `install-<p>-plugin`
/// script.
fn install_plugin(devenv: &str) -> (String, String) {
    let (_, after) = devenv
        .split_once("installPlugin = p: ''")
        .expect("devenv.nix defines installPlugin as a '' string");
    let (body, _) = after.split_once("'';").expect("installPlugin is closed");
    ("installPlugin".to_string(), body.to_string())
}

#[test]
fn a_script_that_builds_reads_the_target_dir_it_built() {
    let devenv = devenv();
    let mut scripts = scripts(&devenv);
    scripts.push(install_plugin(&devenv));
    let mut checked = Vec::new();
    for (name, body) in &scripts {
        if !body.contains("cargo build") || !body.contains("target-dir") {
            continue;
        }
        let calls = body.matches("target-dir").count();
        let anchored = body.matches("target-dir .").count();
        assert_eq!(
            calls, anchored,
            "`{name}` runs `cargo build` in the current workspace but reads \
             artifacts with a bare `target-dir`, which answers for \
             `$DEVENV_ROOT` — another checkout when run from a worktree. Use \
             `target-dir .`."
        );
        checked.push(name.as_str());
    }
    // Without this, a loop that finds no script passes.
    for want in ["e2e", "installPlugin", "install-release-build"] {
        assert!(checked.contains(&want), "{want} not checked: {checked:?}");
    }
}

/// An empty cargo workspace in `dir`.
fn workspace(dir: &Path) -> PathBuf {
    std::fs::write(dir.join("Cargo.toml"), "[workspace]\nmembers = []\n")
        .expect("write Cargo.toml");
    dir.canonicalize().expect("canonicalize")
}

/// Run `target-dir`'s own text from `cwd`, with the shell started in `root`.
fn target_dir(root: &Path, cwd: &Path, args: &[&str]) -> String {
    let devenv = devenv();
    let body = scripts(&devenv)
        .into_iter()
        .find(|(name, _)| name == "target-dir")
        .map(|(_, body)| body)
        .expect("devenv.nix defines target-dir");
    // Nix unescapes `''${` to `${` before the shell sees it.
    let body = body.replace("''${", "${");
    let out = Command::new("bash")
        .arg("-c")
        .arg(body)
        .arg("target-dir")
        .args(args)
        .current_dir(cwd)
        .env("DEVENV_ROOT", root)
        .output()
        .expect("run bash");
    assert!(
        out.status.success(),
        "target-dir failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf-8")
        .trim()
        .to_string()
}

#[test]
fn target_dir_answers_for_the_shell_root_unless_given_a_dir() {
    let root = tempfile::tempdir().expect("tempdir");
    let other = tempfile::tempdir().expect("tempdir");
    let root = workspace(root.path());
    let worktree = workspace(other.path());

    // Without an argument: the checkout the shell was started in, from any
    // directory. `run-release` against another project needs this.
    assert_eq!(
        target_dir(&root, &worktree, &[]),
        root.join("target").display().to_string()
    );
    // With `.`: the workspace the caller is in. A script that has just built
    // needs this.
    assert_eq!(
        target_dir(&root, &worktree, &["."]),
        worktree.join("target").display().to_string()
    );
}
